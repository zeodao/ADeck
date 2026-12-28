import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient } from "../../api/client";
import type { AttentionCard, SpecQueryResult, Stage2SubState } from "../../api/client";
import {
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  type BriefSummary,
  type RoundResponse,
} from "../../api/hub_rest";
import { isBriefArchived } from "../../lib/brief_archive";
import { messageOf } from "../../lib/format";
import { groupTurnsIntoArgumentRounds, partitionArgumentRounds } from "../../lib/grill_composer";
import { navigate } from "../../lib/router";
import { DomainDocDraftPanel, GrillLedgerPanel, SpecQueryDrawer } from "../spec";
import { MarkdownContent } from "../markdown";
import {
  AlertBanner,
  Badge,
  Button,
  CancelBriefButton,
  CancelBriefDialog,
  CancelBriefFeedback,
  DisclosureCard,
  LoadingState,
  useCancelBrief,
} from "../ui";
import { GrillReviewPanel } from "./GrillReviewPanel";
import { ReportPanel, type StageTwoTransition } from "./ReportPanel";
import { RoundTimeline } from "./RoundTimeline";
import { SpecSnapshotGatePanel } from "./SpecSnapshotGatePanel";
import { Stage2Stepper } from "./Stage2Stepper";

export interface SpecifyTabProps {
  client: PanelClient;
  projectId?: string;
  brief: BriefSummary;
  round: RoundResponse | null;
  cards: AttentionCard[];
  specQueries: SpecQueryResult[];
  /** Optional historical round number from `?round=N`. */
  viewingRound?: number | null;
  /** Bumped by SSE store when round list should refresh. */
  roundListVersion?: number;
  /** When hosted inside `BriefWorkspace`, the workspace header owns CancelBrief. */
  hideCancelBrief?: boolean;
  /** When the brief has moved past Specify or is cancelled, disable Stage 2 mutations. */
  readOnly?: boolean;
}

/** Stage 2 Specify tab: Stage 2 substate stepper, Round timeline, Spec Query drawer, Grill Q&A, and Comparison Report. */
export function SpecifyTab({
  client,
  projectId,
  brief,
  round,
  cards,
  specQueries,
  viewingRound = null,
  roundListVersion = 0,
  hideCancelBrief = false,
  readOnly = false,
}: SpecifyTabProps): ReactElement {
  const { t } = useTranslation();
  const [pending, setPending] = useState<StageTwoTransition | null>(null);
  const [specQueryOpen, setSpecQueryOpen] = useState(false);
  const [historicalRound, setHistoricalRound] = useState<RoundResponse | null>(null);
  const [loadingHistorical, setLoadingHistorical] = useState(false);
  const [historicalError, setHistoricalError] = useState<string | null>(null);

  const cancelBrief = useCancelBrief(
    client,
    brief.brief_id,
    brief.stage,
    t("spec.stage2.cancelBriefOutcome", { title: brief.requirement.title }),
  );
  const hubSubstate = brief.stage2_substate;
  const hubRound = brief.active_round;

  useEffect(() => {
    setPending(null);
  }, [hubSubstate, hubRound]);

  const isHistorical =
    viewingRound !== null && viewingRound !== undefined && viewingRound !== hubRound;

  useEffect(() => {
    if (!isHistorical || viewingRound === null) {
      setHistoricalRound(null);
      setHistoricalError(null);
      setLoadingHistorical(false);
      return;
    }
    let cancelled = false;
    setLoadingHistorical(true);
    setHistoricalError(null);
    void (async () => {
      try {
        const fetched = await client.getRound(brief.brief_id, viewingRound);
        if (!cancelled) setHistoricalRound(fetched);
      } catch (failure) {
        if (!cancelled) {
          setHistoricalRound(null);
          setHistoricalError(messageOf(failure));
        }
      } finally {
        if (!cancelled) setLoadingHistorical(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, brief.brief_id, isHistorical, viewingRound]);

  const isArchived = isBriefArchived(brief);
  const effectiveReadOnly = readOnly || isArchived;
  const isCancelled = cancelBrief.isCancelled || brief.stage === "cancelled";
  const substate = pending?.substate ?? hubSubstate;
  const activeRound = pending?.round ?? hubRound;
  const effectiveProjectId = projectId ?? brief.project_id;
  const report = round?.comparison_report ?? null;
  const specSnapshot = round?.spec_snapshot ?? null;
  const gate = cards.find((card) => card.kind === "stage2_spec_gate") ?? null;
  const grillCard = cards.find((card) => card.kind === "stage2_grill") ?? null;
  const recovery = cards.find((card) => card.kind === "degraded_recovery") ?? null;
  const substateText = t(`spec.stage2.substate.${substate}`);
  const showRoundTimeline = activeRound > 1 || isHistorical || report !== null;
  const argumentRounds = groupTurnsIntoArgumentRounds(round?.chat_turns ?? []);
  const partitionedRounds = partitionArgumentRounds(argumentRounds, {
    substate,
    readOnly: effectiveReadOnly || isCancelled || isHistorical,
  });

  return (
    <section className="space-y-3" aria-labelledby="stage2-title">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 id="stage2-title" className="text-base font-semibold text-ink m-0">
          {t("spec.stage2.title")}
        </h2>
        {!hideCancelBrief && !isCancelled && !isHistorical && (
          <CancelBriefButton
            cancelling={cancelBrief.cancelling}
            disabled={effectiveReadOnly}
            label={t("spec.stage2.cancelBriefButton")}
            cancellingLabel={t("spec.stage2.cancellingBrief")}
            testId="cancel-brief-btn"
            onClick={cancelBrief.openConfirm}
          />
        )}
      </div>

      <Stage2Stepper
        substate={substate}
        activeRound={activeRound}
        {...(round?.grill_round !== undefined ? { grillRound: round.grill_round } : {})}
        argumentRound={partitionedRounds.currentDisplayRoundNumber}
        fastTrack={brief.fast_track}
        hasComparisonReport={report !== null}
        hasSpecSnapshot={specSnapshot !== null}
        isCancelled={isCancelled}
        specQueryOpen={specQueryOpen}
        onToggleSpecQuery={() => setSpecQueryOpen((open) => !open)}
      />

      {showRoundTimeline && (
        <RoundTimeline
          client={client}
          projectId={effectiveProjectId}
          briefId={brief.brief_id}
          activeRound={activeRound}
          viewingRound={viewingRound}
          substate={substate}
          briefStage={brief.stage ?? "specify"}
          refreshToken={roundListVersion}
        />
      )}

      <DisclosureCard
        testId="specify-brief-peek"
        title={t("spec.stage2.briefPeek.title")}
        meta={
          brief.requirement.target_modules.length > 0 ? (
            <Badge tone="neutral">{brief.requirement.target_modules.length}</Badge>
          ) : undefined
        }
      >
        <div className="space-y-3 text-sm">
          <div className="space-y-1">
            <div className="text-xs font-semibold uppercase tracking-wide text-ink-muted">
              {t("spec.stage2.briefPeek.goalLabel")}
            </div>
            <MarkdownContent compact content={brief.requirement.goal} />
          </div>
          <div className="space-y-1">
            <div className="text-xs font-semibold uppercase tracking-wide text-ink-muted">
              {t("spec.stage2.briefPeek.modulesLabel")}
            </div>
            {brief.requirement.target_modules.length === 0 ? (
              <p className="text-xs text-ink-muted m-0">{t("spec.stage2.briefPeek.noModules")}</p>
            ) : (
              <div className="flex flex-wrap gap-1.5">
                {brief.requirement.target_modules.map((mod) => (
                  <Badge key={mod} tone="info">
                    <span className="font-mono">{mod}</span>
                  </Badge>
                ))}
              </div>
            )}
          </div>
          <div className="space-y-1">
            <div className="text-xs font-semibold uppercase tracking-wide text-ink-muted">
              {t("spec.stage2.briefPeek.constraintsLabel")}
            </div>
            {brief.requirement.constraints.length === 0 ? (
              <p className="text-xs text-ink-muted m-0">
                {t("spec.stage2.briefPeek.noConstraints")}
              </p>
            ) : (
              <ul className="m-0 pl-4 list-disc space-y-0.5 text-xs text-ink-secondary">
                {brief.requirement.constraints.map((c, idx) => (
                  <li key={idx}>{c}</li>
                ))}
              </ul>
            )}
          </div>
        </div>
      </DisclosureCard>

      <SpecQueryDrawer
        open={specQueryOpen}
        onClose={() => setSpecQueryOpen(false)}
        client={client}
        briefId={brief.brief_id}
        activeRound={isHistorical && viewingRound !== null ? viewingRound : activeRound}
        queries={specQueries}
        readOnly={effectiveReadOnly || isHistorical || isCancelled}
      />

      {!hideCancelBrief && (
        <CancelBriefFeedback
          isCancelled={isCancelled}
          cancelledBanner={t("spec.stage2.cancelledBanner")}
          cancelledBannerTestId="brief-cancelled-banner"
          outcome={cancelBrief.outcome}
          error={cancelBrief.error}
        />
      )}

      {isHistorical && viewingRound !== null ? (
        <div className="space-y-4">
          <AlertBanner tone="info" liveRole="status" data-testid="historical-round-banner">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span>
                {t("workspace.roundTimeline.viewingHistoricalBanner", { round: viewingRound })}
              </span>
              <Button
                type="button"
                variant="secondary"
                size="sm"
                data-testid="return-active-round-btn"
                onClick={() =>
                  navigate({
                    kind: "brief-workspace",
                    projectId: effectiveProjectId,
                    briefId: brief.brief_id,
                    stage: "specify",
                    round: null,
                  })
                }
              >
                {t("workspace.roundTimeline.returnToActive")}
              </Button>
            </div>
          </AlertBanner>

          {loadingHistorical ? (
            <LoadingState message={t("workspace.roundTimeline.loadingRound", { round: viewingRound })} />
          ) : historicalError !== null ? (
            <AlertBanner tone="danger">
              {t("workspace.roundTimeline.loadRoundError", {
                round: viewingRound,
                error: historicalError,
              })}
            </AlertBanner>
          ) : historicalRound !== null && historicalRound.spec_snapshot != null ? (
            <SpecSnapshotGatePanel
              client={client}
              projectId={effectiveProjectId}
              briefId={brief.brief_id}
              snapshot={historicalRound.spec_snapshot}
              chatTurns={historicalRound.chat_turns ?? []}
              gate={null}
              onDecided={setPending}
              readOnly
            />
          ) : historicalRound !== null && historicalRound.comparison_report !== null ? (
            <ReportPanel
              client={client}
              report={historicalRound.comparison_report}
              round={viewingRound}
              gate={null}
              grillLedger={historicalRound.grill_ledger ?? null}
              domainDocDraft={
                historicalRound.comparison_report.domain_doc_draft ??
                historicalRound.domain_doc_draft ??
                null
              }
              onDecided={setPending}
              readOnly
            />
          ) : historicalRound !== null ? (
            <div className="space-y-4">
              <DomainDocDraftPanel draft={historicalRound.domain_doc_draft ?? null} />
              <GrillLedgerPanel ledger={historicalRound.grill_ledger ?? null} defaultOpen />
            </div>
          ) : null}
        </div>
      ) : isCancelled ? (
        specSnapshot !== null ? (
          <SpecSnapshotGatePanel
            client={client}
            projectId={effectiveProjectId}
            briefId={brief.brief_id}
            snapshot={specSnapshot}
            chatTurns={round?.chat_turns ?? []}
            gate={null}
            onDecided={setPending}
            readOnly
            archived={isArchived}
          />
        ) : report !== null ? (
          <ReportPanel
            client={client}
            report={report}
            round={activeRound}
            gate={null}
            grillLedger={round?.grill_ledger ?? null}
            domainDocDraft={report.domain_doc_draft ?? round?.domain_doc_draft ?? null}
            onDecided={setPending}
            readOnly
            archived={isArchived}
          />
        ) : null
      ) : substate === "failed_degraded" ? (
        <DegradedRecovery
          client={client}
          round={activeRound}
          card={recovery}
          onDecided={setPending}
          readOnly={effectiveReadOnly}
        />
      ) : (substate === "worker_exploring" ||
          substate === "wrapping_up" ||
          substate === "worker_comparing") &&
        recovery !== null ? (
        <Stage2SessionRecovery
          client={client}
          round={activeRound}
          substate={substate}
          card={recovery}
          readOnly={effectiveReadOnly}
        />
      ) : substate === "worker_exploring" ||
        substate === "wait_grill_answer" ||
        substate === "wrapping_up" ? (
        <GrillReviewPanel
          client={client}
          brief={brief}
          round={round}
          activeRound={activeRound}
          substate={substate}
          card={grillCard}
          onDecided={setPending}
          readOnly={effectiveReadOnly}
          archived={isArchived}
        />
      ) : specSnapshot !== null &&
        (substate === "wait_decision" || (effectiveReadOnly && substate === "spec_frozen")) ? (
        <SpecSnapshotGatePanel
          client={client}
          projectId={effectiveProjectId}
          briefId={brief.brief_id}
          snapshot={specSnapshot}
          chatTurns={round?.chat_turns ?? []}
          gate={gate}
          onDecided={setPending}
          readOnly={effectiveReadOnly}
          archived={isArchived}
        />
      ) : report !== null &&
        (substate === "wait_decision" || (effectiveReadOnly && substate === "spec_frozen")) ? (
        <ReportPanel
          client={client}
          report={report}
          round={activeRound}
          gate={gate}
          grillLedger={round?.grill_ledger ?? null}
          domainDocDraft={report.domain_doc_draft ?? round?.domain_doc_draft ?? null}
          onDecided={setPending}
          readOnly={effectiveReadOnly}
          archived={isArchived}
        />
      ) : substate === "spec_frozen" ? (
        <AlertBanner tone="success" liveRole="status">
          {t("spec.stage2.frozenNotice")}
        </AlertBanner>
      ) : (
        <LoadingState
          message={t("spec.stage2.runningNotice", {
            round: activeRound,
            substate: substateText.toLowerCase(),
          })}
        />
      )}

      {!hideCancelBrief && (
        <CancelBriefDialog
          open={cancelBrief.confirmOpen}
          title={t("spec.stage2.cancelBriefTitle")}
          description={t("spec.stage2.cancelBriefPrompt", { title: brief.requirement.title })}
          confirmLabel={t("spec.stage2.cancelBriefConfirm")}
          cancellingLabel={t("spec.stage2.cancellingBrief")}
          cancelling={cancelBrief.cancelling}
          testId="cancel-brief-confirm"
          onConfirm={() => void cancelBrief.executeCancel()}
          onCancel={cancelBrief.closeConfirm}
        />
      )}
    </section>
  );
}

function DegradedRecovery({
  client,
  round,
  card,
  onDecided,
  readOnly = false,
}: {
  client: PanelClient;
  round: number;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
}): ReactElement {
  const { t } = useTranslation();
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  async function recover(optionId: string, substate: Stage2SubState): Promise<void> {
    if (card === null || readOnly) return;
    setBusy(optionId);
    setError(null);
    try {
      await client.resolveCard(card.card_id, { chosen_option_id: optionId });
      onDecided({ round, substate });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  return (
    <AlertBanner
      tone="danger"
      title={<h3 className="text-sm font-semibold text-ink m-0">{t("spec.stage2.degraded.title")}</h3>}
      className="space-y-3"
    >
      <p className="m-0">{card?.question ?? t("spec.stage2.degraded.fallbackQuestion")}</p>
      <div
        aria-disabled={readOnly || undefined}
        className={`flex flex-wrap gap-2 pt-2${readOnly ? " opacity-50 cursor-not-allowed" : ""}`}
      >
        <Button
          variant="primary"
          size="sm"
          disabled={readOnly || card === null || busy !== null}
          aria-disabled={readOnly || card === null || busy !== null || undefined}
          onClick={() => void recover(CARD_OPTION_RETRY_MCP, "mcp_solving")}
        >
          {busy === CARD_OPTION_RETRY_MCP
            ? t("spec.stage2.degraded.retrying")
            : t("spec.stage2.degraded.retryMcp")}
        </Button>
        <Button
          variant="secondary"
          size="sm"
          disabled={readOnly || card === null || busy !== null}
          aria-disabled={readOnly || card === null || busy !== null || undefined}
          onClick={() => void recover(CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, "worker_comparing")}
        >
          {t("spec.stage2.degraded.degradeSingle")}
        </Button>
      </div>
      {error !== null && <p className="text-xs font-medium text-danger m-0">{error}</p>}
    </AlertBanner>
  );
}

function Stage2SessionRecovery({
  client,
  round,
  substate,
  card,
  readOnly = false,
}: {
  client: PanelClient;
  round: number;
  substate: "worker_exploring" | "wrapping_up" | "worker_comparing";
  card: AttentionCard;
  readOnly?: boolean;
}): ReactElement {
  const { t } = useTranslation();
  const [busy, setBusy] = useState(false);
  const [retriedCardId, setRetriedCardId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const retryOption = card.options.find(
    (option) => option.option_id === CARD_OPTION_RETRY_STAGE2_SESSION,
  );
  const alreadyRetried = retriedCardId === card.card_id;

  async function retrySession(): Promise<void> {
    if (readOnly) return;
    setBusy(true);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: CARD_OPTION_RETRY_STAGE2_SESSION,
      });
      setRetriedCardId(card.card_id);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(false);
    }
  }

  return (
    <AlertBanner
      tone="danger"
      title={
        <h3 className="text-sm font-semibold text-ink m-0">
          {t("spec.stage2.sessionRecovery.title")}
        </h3>
      }
      data-testid="stage2-session-recovery"
    >
      <p className="m-0">{card.question}</p>
      <div
        aria-disabled={readOnly || undefined}
        className={`mt-3 flex flex-wrap items-center gap-2${readOnly ? " opacity-50 cursor-not-allowed" : ""}`}
      >
        <Button
          variant="primary"
          size="sm"
          disabled={readOnly || busy || alreadyRetried}
          aria-disabled={readOnly || busy || alreadyRetried || undefined}
          onClick={() => void retrySession()}
        >
          {busy
            ? t("spec.stage2.sessionRecovery.retrying")
            : (retryOption?.label ?? t("spec.stage2.sessionRecovery.retryButton"))}
        </Button>
      </div>
      {alreadyRetried && (
        <p
          role="status"
          className="mt-2 text-xs font-medium text-success m-0"
          data-testid="stage2-retry-status"
        >
          {t("spec.stage2.sessionRecovery.dispatched", {
            round,
            substate: t(`spec.stage2.substate.${substate}`).toLowerCase(),
          })}
        </p>
      )}
      {error !== null && <p className="mt-2 text-xs font-medium text-danger m-0">{error}</p>}
    </AlertBanner>
  );
}
