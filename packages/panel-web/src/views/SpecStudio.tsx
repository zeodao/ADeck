/**
 * The Discuss & Spec Studio: Stage 1 brief authoring against the repository baseline, and Stage 2's
 * conclusion-first review of the dual-proposal `ComparisonReport`.
 *
 * @see docs/specs/m5-panel-web.md §Solution §3
 * @see docs/specs/panel-web-ui-redesign.md §6.3
 */
import "../i18n";
import type { TFunction } from "i18next";
import {
  CheckCircle2,
  Cpu,
  FileCode2,
  FolderTree,
  Loader2,
  Lock,
  MessageSquareText,
  RefreshCw,
  RotateCcw,
  Send,
  Terminal,
  Zap,
} from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import { buildQuestionAnswers, type PanelClient } from "../api/client";
import type {
  AttentionCard,
  ComparisonReport,
  ModuleTopologyEntry,
  RealityVerdict,
  RepoBaselineFacts,
  RequirementBrief,
  SpecQueryResult,
  Stage2SubState,
  TicketDAGDraft,
  TicketDraftItem,
} from "../api/client";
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
  type ResolveCardRequest,
  type RoundResponse,
} from "../api/hub_rest";
import type { SseStore } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import {
  AdoptedRejectedColumns,
  type DagText,
  DomainDocDraftPanel,
  GrillLedgerPanel,
  OpenQuestionPicker,
  ProposalView,
  RawProposalsPanel,
  RealityCheckBar,
  SpecQueryDrawer,
  TicketDagEditor,
} from "../components/spec";
import {
  AlertBanner,
  Badge,
  Button,
  CancelBriefButton,
  CancelBriefDialog,
  CancelBriefFeedback,
  Card,
  DisclosureCard,
  StatusDot,
  useCancelBrief,
} from "../components/ui";
import { messageOf } from "../lib/format";
import { usePanelState } from "../lib/use_panel_state";

/**
 * Re-exported M1-generated Stage 2 card option constants (`panel_protocol::CARD_OPTION_CONSTANTS`,
 * ADR-0008 §7) so callers and tests stay anchored to the single Rust-generated vocabulary.
 */
export {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CONTINUE_GRILL,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_FINISH_GRILL,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
};

/** What the studio needs from the console shell. */
export interface SpecStudioProps {
  /** The REST client every decision goes through. */
  client: PanelClient;
  /** The live console state; the Hub's own project, brief and round records. */
  store: SseStore;
  /** The project the brief is scoped from. */
  projectId: string;
  /** The brief under review; `null`/absent while Stage 1 is still being drafted. */
  briefId?: string | null;
  /** Clock for `RequirementBrief.created_at_ms`, injected for a fixed "now" in tests. */
  now?: () => number;
}

/** The label a Stage 2 sub-state reads as in the status line. */
export function stage2SubstateLabel(substate: Stage2SubState): string {
  switch (substate) {
    case "worker_exploring":
      return "Worker exploring";
    case "wait_grill_answer":
      return "Waiting for grill answers";
    case "mcp_solving":
      return "MCP solving";
    case "worker_comparing":
      return "Comparing proposals";
    case "wait_decision":
      return "Waiting for your decision";
    case "spec_frozen":
      return "Spec frozen";
    case "failed_degraded":
      return "Degraded — external MCP unavailable";
  }
}

const INPUT_CLASS =
  "w-full rounded-[8px] border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

/** The Discuss & Spec Studio. */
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
        <StageOneDraft
          client={client}
          projectId={projectId}
          facts={project?.baseline_facts ?? null}
          now={now}
          onFrozen={setFrozen}
          onRefreshBaseline={() => store.refreshProjectsNow()}
        />
      ) : (
        <StageTwoReview
          client={client}
          brief={summary}
          round={state.roundsByBriefId[activeBriefId] ?? null}
          cards={selectOpenCards(state).filter((card) => card.brief_id === activeBriefId)}
          specQueries={state.specQueriesByBriefId[activeBriefId] ?? []}
        />
      )}
    </section>
  );
}

// ---------------------------------------------------------------------------
// Stage 1
// ---------------------------------------------------------------------------

/** Stage 1: two-column `RepoBaselineFacts` (left) + `RequirementBrief` form (right). */
function StageOneDraft({
  client,
  projectId,
  facts,
  now,
  onFrozen,
  onRefreshBaseline,
}: {
  client: PanelClient;
  projectId: string;
  facts: RepoBaselineFacts | null;
  now: () => number;
  onFrozen: (brief: BriefSummary) => void;
  onRefreshBaseline?: () => Promise<void>;
}): ReactElement {
  const { t } = useTranslation();
  const [title, setTitle] = useState("");
  const [goal, setGoal] = useState("");
  const [constraints, setConstraints] = useState("");
  const [targetModules, setTargetModules] = useState<string[]>([]);
  const [fastTrack, setFastTrack] = useState(false);
  const [freezing, setFreezing] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function refreshBaseline(): Promise<void> {
    if (onRefreshBaseline === undefined) return;
    setError(null);
    setRefreshing(true);
    try {
      await onRefreshBaseline();
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setRefreshing(false);
    }
  }

  function toggleModule(path: string): void {
    setTargetModules((picked) =>
      picked.includes(path) ? picked.filter((entry) => entry !== path) : [...picked, path],
    );
  }

  async function freeze(): Promise<void> {
    if (facts === null) return;
    setFreezing(true);
    setError(null);
    const brief: RequirementBrief = {
      brief_id: newBriefId(),
      project_id: projectId,
      title: title.trim(),
      goal: goal.trim(),
      constraints: splitLines(constraints),
      target_modules: targetModules,
      fast_track: fastTrack,
      created_at_ms: now(),
    };
    try {
      const reply = await client.createBrief(projectId, {
        brief,
        head_commit_sha: facts.head_commit_sha,
      });
      onFrozen(reply.brief);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setFreezing(false);
    }
  }

  return (
    <section className="space-y-4" aria-labelledby="stage1-title">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 id="stage1-title" className="text-base font-semibold text-ink m-0">
          {t("spec.stage1.title")}
        </h2>
        <div className="flex flex-wrap items-center gap-2">
          {facts !== null && (
            <Badge tone="neutral" mono>
              HEAD {facts.head_commit_sha.slice(0, 7)}
            </Badge>
          )}
          <Button
            type="button"
            variant="secondary"
            size="sm"
            data-testid="refresh-baseline-btn"
            disabled={refreshing || onRefreshBaseline === undefined}
            onClick={() => void refreshBaseline()}
          >
            <RefreshCw
              className={`size-3.5 ${refreshing ? "motion-safe:animate-spin" : ""}`}
              strokeWidth={1.75}
              aria-hidden="true"
            />
            <span>
              {refreshing
                ? t("spec.stage1.refreshingBaseline")
                : t("spec.stage1.refreshBaseline")}
            </span>
          </Button>
        </div>
      </div>

      {facts === null ? (
        <Card className="py-8 text-center space-y-2">
          <Loader2
            className="mx-auto size-5 text-accent motion-safe:animate-spin"
            strokeWidth={1.75}
            aria-hidden="true"
          />
          <p className="text-sm text-ink-secondary m-0">{t("spec.stage1.waitingBaseline")}</p>
        </Card>
      ) : (
        <div className="grid grid-cols-1 gap-5 lg:grid-cols-12 items-start">
          {/* Left column: RepoBaselineFacts */}
          <div className="space-y-4 lg:col-span-5">
            <Card className="space-y-4">
              <div className="space-y-1.5">
                <div className="flex items-center gap-2">
                  <FolderTree className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-sm font-semibold text-ink m-0">
                    {t("spec.stage1.modulesHeading")}
                  </h3>
                </div>
                <p className="text-xs text-ink-secondary m-0">{t("spec.stage1.modulesHint")}</p>
              </div>

              <ul
                className="module-tree space-y-2 m-0 p-0 list-none"
                aria-label="Module topology"
              >
                {facts.module_topology.map((module) => (
                  <li key={module.path}>
                    <ModulePicker
                      module={module}
                      picked={targetModules.includes(module.path)}
                      onToggle={toggleModule}
                    />
                  </li>
                ))}
              </ul>

              <div className="space-y-2 border-t border-border-subtle pt-3">
                <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-secondary">
                  <Cpu className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-xs font-semibold text-ink-secondary m-0">
                    {t("spec.stage1.techStackHeading")}
                  </h3>
                </div>
                <ul className="flex flex-wrap gap-1.5 m-0 p-0 list-none" aria-label="Tech stack">
                  {facts.tech_stack.map((entry) => (
                    <li key={entry}>
                      <Badge tone="neutral">{entry}</Badge>
                    </li>
                  ))}
                </ul>
              </div>

              <div className="space-y-2 border-t border-border-subtle pt-3">
                <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-secondary">
                  <Terminal className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-xs font-semibold text-ink-secondary m-0">
                    {t("spec.stage1.commandsHeading")}
                  </h3>
                </div>
                <ul
                  className="space-y-1.5 m-0 p-0 list-none"
                  aria-label={t("spec.stage1.commandsAria")}
                >
                  {facts.build_and_test_cmds.map((command) => (
                    <li key={command}>
                      <code className="font-mono-tabular block rounded-[8px] border border-border-subtle bg-subtle px-2.5 py-1.5 text-xs text-ink">
                        {command}
                      </code>
                    </li>
                  ))}
                </ul>
              </div>
            </Card>
          </div>

          {/* Right column: RequirementBrief Form */}
          <div className="lg:col-span-7">
            <Card>
              <form
                className="brief-draft space-y-4"
                onSubmit={(event) => {
                  event.preventDefault();
                  void freeze();
                }}
              >
                <h3 className="text-base font-semibold text-ink m-0">
                  {t("spec.stage1.briefHeading")}
                </h3>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-title"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.titleLabel")}
                  </label>
                  <input
                    id="brief-title"
                    name="brief-title"
                    placeholder={t("spec.stage1.titlePlaceholder")}
                    value={title}
                    onChange={(event) => setTitle(event.target.value)}
                    className={`${INPUT_CLASS} h-9`}
                  />
                </div>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-goal"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.goalLabel")}
                  </label>
                  <textarea
                    id="brief-goal"
                    name="brief-goal"
                    rows={4}
                    placeholder={t("spec.stage1.goalPlaceholder")}
                    value={goal}
                    onChange={(event) => setGoal(event.target.value)}
                    className={INPUT_CLASS}
                  />
                </div>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-constraints"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.constraintsLabel")}
                  </label>
                  <textarea
                    id="brief-constraints"
                    name="brief-constraints"
                    rows={3}
                    placeholder={t("spec.stage1.constraintsPlaceholder")}
                    value={constraints}
                    onChange={(event) => setConstraints(event.target.value)}
                    className={`${INPUT_CLASS} font-mono-tabular text-xs`}
                  />
                </div>

                <div
                  className={`rounded-[10px] border p-3.5 transition-colors ${
                    fastTrack
                      ? "border-accent-border bg-accent-soft"
                      : "border-border-subtle bg-subtle/60"
                  }`}
                >
                  <label
                    htmlFor="brief-fast-track"
                    className="flex items-center gap-2.5 cursor-pointer text-sm font-semibold text-ink"
                  >
                    <input
                      id="brief-fast-track"
                      name="brief-fast-track"
                      type="checkbox"
                      checked={fastTrack}
                      onChange={(event) => setFastTrack(event.target.checked)}
                      className="size-4 accent-accent"
                    />
                    <Zap className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                    <span>{t("spec.stage1.fastTrackLabel")}</span>
                  </label>
                  <p className="mt-1.5 pl-6 text-xs text-ink-secondary m-0 leading-relaxed">
                    {t("spec.stage1.fastTrackHint")}
                  </p>
                </div>

                <div className="flex items-center justify-end pt-1">
                  <Button
                    type="submit"
                    variant="primary"
                    disabled={freezing || title.trim() === "" || goal.trim() === ""}
                  >
                    <Lock className="size-4" strokeWidth={1.75} aria-hidden="true" />
                    <span>
                      {freezing ? t("spec.stage1.freezing") : t("spec.stage1.freezeButton")}
                    </span>
                  </Button>
                </div>
              </form>

              {error !== null && (
                <div className="mt-3">
                  <AlertBanner tone="danger">{error}</AlertBanner>
                </div>
              )}
            </Card>
          </div>
        </div>
      )}
    </section>
  );
}

/** One module of the baseline's topology, with its dependencies and a pick toggle. */
function ModulePicker({
  module,
  picked,
  onToggle,
}: {
  module: ModuleTopologyEntry;
  picked: boolean;
  onToggle: (path: string) => void;
}): ReactElement {
  const { t } = useTranslation();

  return (
    <label
      className={`flex items-start gap-2.5 rounded-[8px] border p-2.5 text-xs cursor-pointer transition-colors ${
        picked
          ? "border-accent-border bg-accent-soft"
          : "border-border-subtle bg-subtle/60 hover:border-border-strong"
      }`}
    >
      <input
        type="checkbox"
        checked={picked}
        onChange={() => onToggle(module.path)}
        className="mt-0.5 size-4 shrink-0 accent-accent"
      />
      <span className="min-w-0 flex-1 space-y-1">
        <span className="block text-ink leading-snug">
          <code className="font-mono-tabular font-semibold text-ink">{module.path}</code> —{" "}
          <span className="text-ink-secondary">{module.summary}</span>
        </span>
        {module.depends_on.length > 0 && (
          <span className="depends block text-[11px] text-ink-muted font-mono-tabular">
            {t("spec.stage1.moduleDependsOn", { deps: module.depends_on.join(", ") })}
          </span>
        )}
      </span>
    </label>
  );
}

// ---------------------------------------------------------------------------
// Stage 2
// ---------------------------------------------------------------------------

/** What a Stage 2 decision leaves on screen until the Hub's own record catches up. */
interface StageTwoTransition {
  round: number;
  substate: Stage2SubState;
}

/** Stage 2, in progress or awaiting the Commander's decision. */
function StageTwoReview({
  client,
  brief,
  round,
  cards,
  specQueries,
}: {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  cards: AttentionCard[];
  specQueries: SpecQueryResult[];
}): ReactElement {
  const { t } = useTranslation();
  const [pending, setPending] = useState<StageTwoTransition | null>(null);
  const [specQueryOpen, setSpecQueryOpen] = useState(false);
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

  const isCancelled = cancelBrief.isCancelled;
  const substate = pending?.substate ?? hubSubstate;
  const activeRound = pending?.round ?? hubRound;
  const report = round?.comparison_report ?? null;
  const gate = cards.find((card) => card.kind === "stage2_spec_gate") ?? null;
  const grillCard = cards.find((card) => card.kind === "stage2_grill") ?? null;
  const recovery = cards.find((card) => card.kind === "degraded_recovery") ?? null;
  const isRunning =
    substate === "worker_exploring" ||
    substate === "mcp_solving" ||
    substate === "worker_comparing";
  const isWaitingHuman = substate === "wait_decision" || substate === "wait_grill_answer";
  const substateText = t(`spec.stage2.substate.${substate}`);

  return (
    <section className="space-y-5" aria-labelledby="stage2-title">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <h2 id="stage2-title" className="text-base font-semibold text-ink m-0">
          {t("spec.stage2.title")}
        </h2>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            variant="secondary"
            size="sm"
            data-testid="toggle-spec-query"
            aria-expanded={specQueryOpen}
            onClick={() => setSpecQueryOpen((open) => !open)}
          >
            <MessageSquareText className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("spec.stage2.specQuery.triggerButton")}</span>
          </Button>
          {!isCancelled && (
            <CancelBriefButton
              cancelling={cancelBrief.cancelling}
              label={t("spec.stage2.cancelBriefButton")}
              cancellingLabel={t("spec.stage2.cancellingBrief")}
              testId="cancel-brief-btn"
              onClick={cancelBrief.openConfirm}
            />
          )}
          <div
            data-testid="stage2-state"
            className={`inline-flex items-center gap-2 rounded-full border px-3 py-1 text-xs font-medium ${
              substate === "failed_degraded"
                ? "border-danger-border bg-danger-bg text-danger"
                : substate === "spec_frozen"
                  ? "border-success-border bg-success-bg text-success"
                  : isWaitingHuman
                    ? "border-accent-border bg-accent-soft text-ink"
                    : "border-info-border bg-info-bg text-ink"
            }`}
          >
            <StatusDot
              tone={
                substate === "failed_degraded"
                  ? "danger"
                  : substate === "spec_frozen"
                    ? "success"
                    : isWaitingHuman
                      ? "warning"
                      : "info"
              }
              pulse={isRunning}
            />
            <span className="font-mono-tabular">
              {t("spec.stage2.roundPrefix", { round: activeRound })} · {substateText}
            </span>
          </div>
        </div>
      </div>

      <SpecQueryDrawer
        open={specQueryOpen}
        onClose={() => setSpecQueryOpen(false)}
        client={client}
        briefId={brief.brief_id}
        activeRound={activeRound}
        queries={specQueries}
      />

      <CancelBriefFeedback
        isCancelled={isCancelled}
        cancelledBanner={t("spec.stage2.cancelledBanner")}
        cancelledBannerTestId="brief-cancelled-banner"
        outcome={cancelBrief.outcome}
        error={cancelBrief.error}
      />

      {isCancelled ? null : substate === "failed_degraded" ? (
        <DegradedRecovery client={client} round={activeRound} card={recovery} onDecided={setPending} />
      ) : (substate === "worker_exploring" || substate === "worker_comparing") &&
        recovery !== null ? (
        <Stage2SessionRecovery
          client={client}
          round={activeRound}
          substate={substate}
          card={recovery}
        />
      ) : substate === "wait_grill_answer" ? (
        <GrillReviewPanel
          client={client}
          brief={brief}
          round={round}
          activeRound={activeRound}
          card={grillCard}
          onDecided={setPending}
        />
      ) : report !== null && substate === "wait_decision" ? (
        <ReportPanel
          client={client}
          report={report}
          round={activeRound}
          gate={gate}
          grillLedger={round?.grill_ledger ?? null}
          domainDocDraft={report.domain_doc_draft ?? round?.domain_doc_draft ?? null}
          onDecided={setPending}
        />
      ) : substate === "spec_frozen" ? (
        <AlertBanner tone="success" liveRole="status">
          {t("spec.stage2.frozenNotice")}
        </AlertBanner>
      ) : (
        <Card className="py-8 text-center space-y-2">
          <Loader2
            className="mx-auto size-5 text-info motion-safe:animate-spin"
            strokeWidth={1.75}
            aria-hidden="true"
          />
          <p className="text-sm text-ink-secondary m-0">
            {t("spec.stage2.runningNotice", {
              round: activeRound,
              substate: substateText.toLowerCase(),
            })}
          </p>
        </Card>
      )}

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
    </section>
  );
}

/** The conclusion-first review of one `ComparisonReport` with Sticky Decision Bar. */
function ReportPanel({
  client,
  report,
  round,
  gate,
  grillLedger,
  domainDocDraft,
  onDecided,
}: {
  client: PanelClient;
  report: ComparisonReport;
  round: number;
  gate: AttentionCard | null;
  grillLedger?: RoundResponse["grill_ledger"];
  domainDocDraft?: RoundResponse["domain_doc_draft"];
  onDecided: (transition: StageTwoTransition) => void;
}): ReactElement {
  const { t } = useTranslation();
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [editablePlan, setEditablePlan] = useState<TicketDAGDraft>(() => report.execution_plan);
  const [dagText, setDagText] = useState<DagText>(() => dagToText(report.execution_plan));
  const [feedback, setFeedback] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const counts = realityCheckCounts(report);

  useEffect(() => {
    setAnswers({});
    setEditablePlan(report.execution_plan);
    setDagText(dagToText(report.execution_plan));
    setFeedback("");
  }, [report]);

  const draft = textToDag(editablePlan, dagText);
  const problems = validateTicketDagWithT(draft, t);
  const unansweredMandatory = report.open_questions.filter(
    (question) => question.mandatory && (answers[question.question_id] ?? "").trim() === "",
  );
  const blocker =
    gate === null
      ? t("spec.stage2.gate.noOpenCard")
      : unansweredMandatory.length > 0
        ? t("spec.stage2.gate.unanswered", { count: unansweredMandatory.length })
        : (problems[0] ?? null);
  const canApprove = blocker === null;

  async function decide(
    optionId: string,
    body: Omit<ResolveCardRequest, "chosen_option_id">,
    transition: StageTwoTransition,
  ): Promise<void> {
    if (gate === null) return;
    setBusy(optionId);
    setError(null);
    try {
      await client.resolveCard(gate.card_id, { chosen_option_id: optionId, ...body });
      onDecided(transition);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  const cannotDecide = gate === null || busy !== null;
  const canRefineMcp =
    !report.fast_track &&
    !report.degraded_single_proposal &&
    report.mcp_proposal != null &&
    (gate === null ||
      gate.options.some((option) => option.option_id === CARD_OPTION_REFINE_MCP_SOLUTION));

  return (
    <div className="space-y-5">
      <RealityCheckBar report={report} counts={counts} />

      {/* 1. Decision items first: open questions & editable ticket DAG */}
      <OpenQuestionPicker
        questions={report.open_questions}
        answers={answers}
        onAnswer={(questionId, answer) =>
          setAnswers((current) => ({ ...current, [questionId]: answer }))
        }
      />

      <TicketDagEditor
        draft={draft}
        text={dagText}
        onChange={setDagText}
        onAddTicket={addTicket}
        onDeleteTicket={deleteTicket}
      />

      <DomainDocDraftPanel draft={domainDocDraft} />

      <GrillLedgerPanel ledger={grillLedger} />

      {/* 2. MCP comparison (collapsed by default) */}
      <DisclosureCard
        testId="mcp-comparison-disclosure"
        title={t("spec.stage2.mcpComparisonHeading")}
        meta={
          <>
            <Badge tone="success" mono>
              {t("spec.stage2.adoptedBadge", { count: report.adopted_from_mcp.length })}
            </Badge>
            <Badge tone="danger" mono>
              {t("spec.stage2.rejectedBadge", { count: report.rejected_from_mcp.length })}
            </Badge>
          </>
        }
      >
        <AdoptedRejectedColumns report={report} />
      </DisclosureCard>

      {/* 3. Full content at the end (collapsed by default) */}
      <DisclosureCard
        testId="synthesized-proposal-disclosure"
        title={t("spec.stage2.synthesizedHeading")}
        meta={
          <>
            <Badge tone="accent">
              {report.synthesized_proposal.estimated_scope.complexity}
            </Badge>
            <Badge tone="neutral" mono>
              {t("spec.stage2.ticketCount", {
                count: report.synthesized_proposal.estimated_scope.estimated_ticket_count,
              })}
            </Badge>
          </>
        }
      >
        <ProposalView body={report.synthesized_proposal} />
      </DisclosureCard>

      <RawProposalsPanel report={report} />

      {/* Sticky Decision Bar */}
      <div
        data-testid="sticky-decision-bar"
        className="sticky bottom-[calc(58px+env(safe-area-inset-bottom))] md:bottom-3 z-20 rounded-[12px] border border-border-strong bg-panel/95 p-3 shadow-[var(--shadow-elevated)] backdrop-blur-md space-y-2.5"
      >
        <div className="flex flex-col gap-2 lg:flex-row lg:items-center lg:justify-between">
          <div className="space-y-0.5">
            <h3 className="text-sm font-semibold text-ink m-0">
              {t("spec.stage2.decision.heading")}
            </h3>
            {blocker !== null ? (
              <p className="text-xs font-medium text-warning m-0" data-testid="approve-gate">
                {blocker}
              </p>
            ) : (
              <p className="inline-flex items-center gap-1.5 text-xs font-medium text-success m-0">
                <CheckCircle2 className="size-3.5" strokeWidth={2} aria-hidden="true" />
                <span>{t("spec.stage2.decision.readyGate")}</span>
              </p>
            )}
          </div>

          <Button
            variant="primary"
            onClick={() => void approve()}
            disabled={!canApprove || busy !== null}
          >
            <Lock className="size-4" strokeWidth={1.75} aria-hidden="true" />
            <span>
              {busy === CARD_OPTION_APPROVE_AND_FREEZE
                ? t("spec.stage2.decision.freezing")
                : t("spec.stage2.decision.approveButton")}
            </span>
          </Button>
        </div>

        <div className="border-t border-border-subtle pt-2.5 space-y-1.5">
          <div className="flex flex-col gap-2 lg:flex-row lg:items-end">
            <div className="flex-1 space-y-1">
              <label
                htmlFor="stage2-feedback"
                className="block text-[11px] font-medium text-ink-secondary"
              >
                {t("spec.stage2.decision.feedbackLabel")}
              </label>
              <textarea
                id="stage2-feedback"
                name="stage2-feedback"
                rows={1}
                placeholder={t("spec.stage2.decision.feedbackPlaceholder")}
                value={feedback}
                onChange={(event) => setFeedback(event.target.value)}
                className={`${INPUT_CLASS} min-h-[36px] py-1.5 resize-y`}
              />
            </div>

            <div className="flex flex-wrap gap-2">
              <Button
                variant="secondary"
                size="sm"
                disabled={cannotDecide || feedback.trim() === ""}
                onClick={() =>
                  void decide(
                    CARD_OPTION_REJECT_AND_RE_EXPLORE,
                    { note: feedback.trim() },
                    { round: round + 1, substate: "worker_exploring" },
                  )
                }
              >
                <RotateCcw className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                <span>{t("spec.stage2.decision.rejectButton")}</span>
              </Button>
              {canRefineMcp && (
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={cannotDecide || feedback.trim() === ""}
                  onClick={() =>
                    void decide(
                      CARD_OPTION_REFINE_MCP_SOLUTION,
                      { note: feedback.trim() },
                      { round: round + 1, substate: "mcp_solving" },
                    )
                  }
                >
                  <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("spec.stage2.decision.refineButton")}</span>
                </Button>
              )}
            </div>
          </div>
        </div>

        {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      </div>
    </div>
  );

  async function approve(): Promise<void> {
    await decide(
      CARD_OPTION_APPROVE_AND_FREEZE,
      {
        open_question_answers: buildQuestionAnswers(report.open_questions, answers),
        ticket_dag: draft,
      },
      { round, substate: "spec_frozen" },
    );
  }

  function addTicket(): void {
    const existingIds = new Set(editablePlan.tickets.map((ticket) => ticket.ticket_id));
    let idx = editablePlan.tickets.length + 1;
    while (existingIds.has(`T-${idx}`)) idx += 1;
    const ticketId = `T-${idx}`;
    const newItem: TicketDraftItem = {
      ticket_id: ticketId,
      title: "",
      objective: "",
      acceptance_criteria: [],
      depends_on: [],
      owned_paths: [],
      shared_readonly_paths: [],
      verify_cmds: [],
    };
    setEditablePlan((current) => ({
      ...current,
      tickets: [...current.tickets, newItem],
    }));
    setDagText((current) => ({
      ...current,
      [ticketId]: {
        title: "",
        objective: "",
        acceptance_criteria: "",
        depends_on: "",
        verify_cmds: "",
        owned_paths: "",
      },
    }));
  }

  function deleteTicket(ticketId: string): void {
    setEditablePlan((current) => ({
      ...current,
      tickets: current.tickets.filter((ticket) => ticket.ticket_id !== ticketId),
    }));
    setDagText((current) => {
      const next = { ...current };
      delete next[ticketId];
      return next;
    });
  }
}

/** Multi-round `/grill-with-docs` Q&A panel before blind MCP / comparison. */
function GrillReviewPanel({
  client,
  brief,
  round,
  activeRound,
  card,
  onDecided,
}: {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  activeRound: number;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
}): ReactElement {
  const { t } = useTranslation();
  const questions = round?.grill_questions ?? [];
  const grillRound = round?.grill_round ?? 1;
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setAnswers({});
    setNote("");
  }, [activeRound, grillRound]);

  const unansweredMandatory = questions.filter(
    (question) => question.mandatory && (answers[question.question_id] ?? "").trim() === "",
  );
  const blocker =
    card === null
      ? t("spec.stage2.grill.noOpenCard")
      : unansweredMandatory.length > 0
        ? t("spec.stage2.grill.unanswered", { count: unansweredMandatory.length })
        : null;
  const canProceed = blocker === null;
  const nextSubstate: Stage2SubState = brief.fast_track ? "worker_comparing" : "mcp_solving";

  async function submitGrill(optionId: string, next: Stage2SubState): Promise<void> {
    if (card === null) return;
    setBusy(optionId);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: optionId,
        open_question_answers: buildQuestionAnswers(questions, answers),
        note: note.trim() === "" ? undefined : note.trim(),
      });
      onDecided({ round: activeRound, substate: next });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  return (
    <div className="space-y-5" data-testid="grill-review-panel">
      <Card className="space-y-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-base font-semibold text-ink m-0">
            {t("spec.stage2.grill.title", { grillRound })}
          </h3>
          {blocker !== null ? (
            <span className="text-xs font-medium text-warning" data-testid="grill-gate">
              {blocker}
            </span>
          ) : (
            <span className="inline-flex items-center gap-1.5 text-xs font-medium text-success">
              <CheckCircle2 className="size-3.5" strokeWidth={2} aria-hidden="true" />
              <span>{t("spec.stage2.grill.readyProceed")}</span>
            </span>
          )}
        </div>
        {card?.question && (
          <p className="text-sm text-ink-secondary leading-relaxed m-0 pt-1 border-t border-border-subtle">
            {card.question}
          </p>
        )}
      </Card>

      <OpenQuestionPicker
        questions={questions}
        answers={answers}
        onAnswer={(questionId, answer) =>
          setAnswers((current) => ({ ...current, [questionId]: answer }))
        }
      />

      <DomainDocDraftPanel draft={round?.domain_doc_draft ?? null} />

      <GrillLedgerPanel ledger={round?.grill_ledger ?? null} defaultOpen />

      <Card className="space-y-3">
        <div className="space-y-1">
          <label htmlFor="stage2-grill-note" className="block text-xs font-medium text-ink-secondary">
            {t("spec.stage2.grill.noteLabel")}
          </label>
          <textarea
            id="stage2-grill-note"
            rows={2}
            placeholder={t("spec.stage2.grill.notePlaceholder")}
            value={note}
            onChange={(event) => setNote(event.target.value)}
            className={`${INPUT_CLASS} resize-y`}
          />
        </div>

        <div className="flex flex-wrap items-center justify-end gap-2">
          <Button
            variant="secondary"
            disabled={card === null || busy !== null}
            onClick={() => void submitGrill(CARD_OPTION_CONTINUE_GRILL, "worker_exploring")}
          >
            <RotateCcw className="size-4" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("spec.stage2.grill.continueButton")}</span>
          </Button>
          <Button
            variant="primary"
            disabled={!canProceed || busy !== null}
            onClick={() => void submitGrill(CARD_OPTION_FINISH_GRILL, nextSubstate)}
          >
            <Send className="size-4" strokeWidth={1.75} aria-hidden="true" />
            <span>
              {brief.fast_track
                ? t("spec.stage2.grill.finishFastTrackButton")
                : t("spec.stage2.grill.finishButton")}
            </span>
          </Button>
        </div>

        {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}
      </Card>
    </div>
  );
}

/** The `FailedDegraded` recovery banner. */
function DegradedRecovery({
  client,
  round,
  card,
  onDecided,
}: {
  client: PanelClient;
  round: number;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
}): ReactElement {
  const { t } = useTranslation();
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  async function recover(optionId: string, substate: Stage2SubState): Promise<void> {
    if (card === null) return;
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
      <div className="flex flex-wrap gap-2 pt-2">
        <Button
          variant="primary"
          size="sm"
          disabled={card === null || busy !== null}
          onClick={() => void recover(CARD_OPTION_RETRY_MCP, "mcp_solving")}
        >
          {busy === CARD_OPTION_RETRY_MCP
            ? t("spec.stage2.degraded.retrying")
            : t("spec.stage2.degraded.retryMcp")}
        </Button>
        <Button
          variant="secondary"
          size="sm"
          disabled={card === null || busy !== null}
          onClick={() => void recover(CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, "worker_comparing")}
        >
          {t("spec.stage2.degraded.degradeSingle")}
        </Button>
      </div>
      {error !== null && <p className="text-xs font-medium text-danger m-0">{error}</p>}
    </AlertBanner>
  );
}

/** Recovery banner for a failed Stage 2 Worker session (`worker_exploring` or `worker_comparing`). */
function Stage2SessionRecovery({
  client,
  round,
  substate,
  card,
}: {
  client: PanelClient;
  round: number;
  substate: "worker_exploring" | "worker_comparing";
  card: AttentionCard;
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
      <div className="mt-3 flex flex-wrap items-center gap-2">
        <Button
          variant="primary"
          size="sm"
          disabled={busy || alreadyRetried}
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

/** The verbatim text of a draft's editable fields, as the editor holds it. */
function dagToText(draft: TicketDAGDraft): DagText {
  const text: DagText = {};
  for (const ticket of draft.tickets) {
    text[ticket.ticket_id] = {
      title: ticket.title,
      objective: ticket.objective,
      acceptance_criteria: ticket.acceptance_criteria.join("\n"),
      depends_on: ticket.depends_on.join(", "),
      verify_cmds: ticket.verify_cmds.join("\n"),
      owned_paths: ticket.owned_paths.join("\n"),
    };
  }
  return text;
}

/**
 * The draft the Commander has edited.
 */
function textToDag(plan: TicketDAGDraft, text: DagText): TicketDAGDraft {
  return {
    ...plan,
    tickets: plan.tickets.map((ticket) => {
      const edited = text[ticket.ticket_id];
      if (edited === undefined) return ticket;
      return {
        ...ticket,
        title: edited.title,
        objective: edited.objective,
        acceptance_criteria: splitLines(edited.acceptance_criteria),
        depends_on: splitDeps(edited.depends_on),
        verify_cmds: splitLines(edited.verify_cmds),
        owned_paths: splitLines(edited.owned_paths),
      };
    }),
  };
}

/**
 * Structural defects an in-place edit can introduce, checked before the Hub is asked.
 */
export function validateTicketDag(draft: TicketDAGDraft): string[] {
  const problems: string[] = [];
  if (draft.tickets.length === 0) return ["The draft has no tickets."];

  const ids = new Set<string>();
  for (const ticket of draft.tickets) {
    if (ids.has(ticket.ticket_id)) problems.push(`${ticket.ticket_id}: duplicate ticket id.`);
    ids.add(ticket.ticket_id);
  }

  for (const ticket of draft.tickets) {
    for (const dependency of ticket.depends_on) {
      if (!ids.has(dependency)) {
        problems.push(`${ticket.ticket_id}: depends on unknown ticket ${dependency}.`);
      }
    }
    if (ticket.verify_cmds.length === 0 || ticket.verify_cmds.some((cmd) => cmd.trim() === "")) {
      problems.push(`${ticket.ticket_id}: verify_cmds must not be empty.`);
    }
    if (ticket.owned_paths.length === 0 || ticket.owned_paths.some((glob) => glob.trim() === "")) {
      problems.push(`${ticket.ticket_id}: owned_paths must not be empty.`);
    }
  }

  const cycle = findCycle(draft);
  if (cycle !== null) problems.push(`The draft has a dependency cycle: ${cycle}.`);
  return problems;
}

function validateTicketDagWithT(draft: TicketDAGDraft, t: TFunction): string[] {
  const problems: string[] = [];
  if (draft.tickets.length === 0) return [t("spec.stage2.validation.noTickets")];

  const ids = new Set<string>();
  for (const ticket of draft.tickets) {
    if (ids.has(ticket.ticket_id)) {
      problems.push(t("spec.stage2.validation.duplicateId", { ticketId: ticket.ticket_id }));
    }
    ids.add(ticket.ticket_id);
  }

  for (const ticket of draft.tickets) {
    for (const dependency of ticket.depends_on) {
      if (!ids.has(dependency)) {
        problems.push(
          t("spec.stage2.validation.unknownDep", {
            ticketId: ticket.ticket_id,
            dep: dependency,
          }),
        );
      }
    }
    if (ticket.verify_cmds.length === 0 || ticket.verify_cmds.some((cmd) => cmd.trim() === "")) {
      problems.push(t("spec.stage2.validation.emptyVerify", { ticketId: ticket.ticket_id }));
    }
    if (ticket.owned_paths.length === 0 || ticket.owned_paths.some((glob) => glob.trim() === "")) {
      problems.push(t("spec.stage2.validation.emptyOwned", { ticketId: ticket.ticket_id }));
    }
  }

  const cycle = findCycle(draft);
  if (cycle !== null) problems.push(t("spec.stage2.validation.cycle", { cycle }));
  return problems;
}

/** The first dependency cycle reachable in `draft`, as `T1 → T2 → T1`, or `null` when acyclic. */
function findCycle(draft: TicketDAGDraft): string | null {
  const byId = new Map(draft.tickets.map((ticket) => [ticket.ticket_id, ticket]));
  const done = new Set<string>();
  const path: string[] = [];

  function walk(ticketId: string): string | null {
    const at = path.indexOf(ticketId);
    if (at !== -1) return [...path.slice(at), ticketId].join(" → ");
    if (done.has(ticketId)) return null;
    const ticket = byId.get(ticketId);
    if (ticket === undefined) return null;
    path.push(ticketId);
    for (const dependency of ticket.depends_on) {
      const found = walk(dependency);
      if (found !== null) return found;
    }
    path.pop();
    done.add(ticketId);
    return null;
  }

  for (const ticket of draft.tickets) {
    const found = walk(ticket.ticket_id);
    if (found !== null) return found;
  }
  return null;
}

/**
 * Count the reality checks by verdict.
 */
export function realityCheckCounts(report: ComparisonReport): Record<RealityVerdict, number> {
  const counts: Record<RealityVerdict, number> = {
    verified: 0,
    conflict: 0,
    infeasible: 0,
    missing_dep: 0,
  };
  for (const check of report.reality_checks) counts[check.verdict] += 1;
  return counts;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/** A fresh brief id, minted here because the Hub stores whatever the brief carries. */
function newBriefId(): string {
  const random = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random()}`;
  return `brief_${random}`;
}

/** Split a textarea into the trimmed, non-empty entries a `RequirementBrief` field holds. */
function splitLines(text: string): string[] {
  return text
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line !== "");
}

/** Split a comma- or newline-separated dependency list into trimmed, non-empty ticket IDs. */
function splitDeps(text: string): string[] {
  return text
    .split(/[,\n]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry !== "");
}
