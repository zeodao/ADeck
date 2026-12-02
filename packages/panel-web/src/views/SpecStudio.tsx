/**
 * The Discuss & Spec Studio: Stage 1 brief authoring against the repository baseline, and Stage 2's
 * conclusion-first review of the dual-proposal `ComparisonReport`.
 *
 * `docs/specs/m5-panel-web.md` §Solution §3 splits the view in two, and so does this file:
 *
 * * **Stage 1** renders the project's pre-synced `RepoBaselineFacts` — the module topology as a
 *   pickable tree, the detected tech stack, and the standard build/test commands — so the Commander
 *   scopes a `RequirementBrief` against what the repository actually contains. `Fast-Track` is one
 *   toggle on the same form. Freezing posts `POST /api/v1/projects/{project_id}/briefs` and the view
 *   moves to Stage 2 for the brief the Hub just accepted.
 * * **Stage 2** is read top-down in one screen: the reality-check stat bar, the synthesized proposal,
 *   what was adopted from the external proposal, what was rejected *with* its `<REPO_ROOT>/…`
 *   evidence, the mandatory `open_questions` selectors, and the editable `TicketDAGDraft` — with the
 *   two raw proposals available, side by side, only when asked for. The spec's Problem Statement §2
 *   is the reason: two long proposals flat on the first screen is what makes a Commander stop
 *   reading and start blind-approving.
 *
 * # Where the state comes from
 *
 * The Hub is the authority on every fact this view shows, so nothing is guessed here:
 * `state.projectsById` carries the baseline, `state.briefsById` the sub-state and active round,
 * `state.roundsByBriefId` the round's `ComparisonReport`, and `state.attentionCardsById` the open
 * card a decision is posted to. `stage2_substate_changed` therefore moves the screen with no reload.
 *
 * # What this view will not do
 *
 * No source code is rendered — even the rejected ideas show a `<REPO_ROOT>`-normalized path and line,
 * never the lines themselves (`docs/specs/m5-panel-web.md` §"Zero Source Code Guarantee in UI").
 *
 * # Decisions this view posts
 *
 * `panel-hub` owns exactly one decision route (`POST /api/v1/attention-inbox/{card_id}/resolve`) and
 * routes the body's `chosen_option_id` to the state machine that owns it
 * (`crates/panel-hub/src/web_api.rs::resolve_route`). `Approve & Freeze Spec` therefore carries the
 * Commander's edited `TicketDAGDraft` and the `open_questions` answers in the same body, which is
 * what ticket M5-T3's fourth criterion asks for.
 */
import { useEffect, useState } from "react";
import type { ReactElement } from "react";

import { buildQuestionAnswers, type PanelClient } from "../api/client";
import type {
  AttentionCard,
  ComparisonReport,
  ModuleTopologyEntry,
  OpenQuestion,
  ProposalBody,
  RealityVerdict,
  RepoBaselineFacts,
  RequirementBrief,
  Stage2SubState,
  TicketDAGDraft,
} from "../api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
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
import { messageOf } from "../lib/format";
import { usePanelState } from "../lib/use_panel_state";

/**
 * Re-exported M1-generated Stage 2 card option constants (`panel_protocol::CARD_OPTION_CONSTANTS`,
 * ADR-0008 §7) so callers and tests stay anchored to the single Rust-generated vocabulary.
 */
export {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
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

/** The Discuss & Spec Studio. */
export function SpecStudio({
  client,
  store,
  projectId,
  briefId = null,
  now = () => Date.now(),
}: SpecStudioProps): ReactElement {
  const state = usePanelState(store);
  // A brief this session froze, held until the next store snapshot carries it: the Hub publishes no
  // frame for a brief the Commander just created.
  const [frozen, setFrozen] = useState<BriefSummary | null>(null);

  const activeBriefId = frozen?.brief_id ?? briefId;
  const summary =
    activeBriefId === null
      ? null
      : (state.briefsById[activeBriefId] ??
        (frozen?.brief_id === activeBriefId ? frozen : null));
  const project = state.projectsById[projectId] ?? null;

  return (
    <section className="spec-studio" aria-labelledby="spec-studio-title">
      <h1 id="spec-studio-title">Discuss &amp; Spec Studio</h1>
      {activeBriefId !== null && summary === null ? (
        <p data-testid="brief-pending">
          Waiting for the Hub&apos;s snapshot of brief <code>{activeBriefId}</code>. A brief the Hub
          has not sent yet is not a new draft: freezing here would mint a second brief.
        </p>
      ) : summary === null || activeBriefId === null ? (
        <StageOneDraft
          client={client}
          projectId={projectId}
          facts={project?.baseline_facts ?? null}
          now={now}
          onFrozen={setFrozen}
        />
      ) : (
        <StageTwoReview
          client={client}
          brief={summary}
          round={state.roundsByBriefId[activeBriefId] ?? null}
          cards={selectOpenCards(state).filter((card) => card.brief_id === activeBriefId)}
        />
      )}
    </section>
  );
}

// ---------------------------------------------------------------------------
// Stage 1
// ---------------------------------------------------------------------------

/** Stage 1: scope a `RequirementBrief` against the project's `RepoBaselineFacts`. */
function StageOneDraft({
  client,
  projectId,
  facts,
  now,
  onFrozen,
}: {
  client: PanelClient;
  projectId: string;
  facts: RepoBaselineFacts | null;
  now: () => number;
  onFrozen: (brief: BriefSummary) => void;
}): ReactElement {
  const [title, setTitle] = useState("");
  const [goal, setGoal] = useState("");
  const [constraints, setConstraints] = useState("");
  const [targetModules, setTargetModules] = useState<string[]>([]);
  const [fastTrack, setFastTrack] = useState(false);
  const [freezing, setFreezing] = useState(false);
  const [error, setError] = useState<string | null>(null);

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
    <section className="stage1" aria-labelledby="stage1-title">
      <h2 id="stage1-title">Stage 1 · Requirement brief</h2>
      {facts === null ? (
        <p>Waiting for this project&apos;s baseline scan from the Worker…</p>
      ) : (
        <>
          <h3>Modules</h3>
          <p>Pick the modules this requirement may touch; they become the brief&apos;s scope.</p>
          <ul className="module-tree" aria-label="Module topology">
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

          <h3>Tech stack</h3>
          <ul aria-label="Tech stack">
            {facts.tech_stack.map((entry) => (
              <li key={entry}>{entry}</li>
            ))}
          </ul>

          <h3>Standard build &amp; test commands</h3>
          <ul aria-label="Baseline commands">
            {facts.build_and_test_cmds.map((command) => (
              <li key={command}>
                <code>{command}</code>
              </li>
            ))}
          </ul>

          <form
            className="brief-draft"
            onSubmit={(event) => {
              event.preventDefault();
              void freeze();
            }}
          >
            <h3>Brief</h3>
            <label htmlFor="brief-title">Title</label>
            <input
              id="brief-title"
              name="brief-title"
              value={title}
              onChange={(event) => setTitle(event.target.value)}
            />
            <label htmlFor="brief-goal">Goal</label>
            <textarea
              id="brief-goal"
              name="brief-goal"
              value={goal}
              onChange={(event) => setGoal(event.target.value)}
            />
            <label htmlFor="brief-constraints">Constraints (one per line)</label>
            <textarea
              id="brief-constraints"
              name="brief-constraints"
              value={constraints}
              onChange={(event) => setConstraints(event.target.value)}
            />
            <label htmlFor="brief-fast-track">
              <input
                id="brief-fast-track"
                name="brief-fast-track"
                type="checkbox"
                checked={fastTrack}
                onChange={(event) => setFastTrack(event.target.checked)}
              />
              Fast-Track
            </label>
            <p className="hint">
              Fast-Track skips the external proposal and builds a single-proposal comparison report
              directly from the repository exploration.
            </p>
            <button type="submit" disabled={freezing || title.trim() === "" || goal.trim() === ""}>
              {freezing ? "Freezing…" : "Freeze brief & start Stage 2"}
            </button>
          </form>

          {error !== null && <p role="alert">{error}</p>}
        </>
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
  return (
    <label>
      <input type="checkbox" checked={picked} onChange={() => onToggle(module.path)} />
      <code>{module.path}</code> — {module.summary}
      {module.depends_on.length > 0 && (
        <span className="depends">
          {" "}
          (depends on {module.depends_on.join(", ")})
        </span>
      )}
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

/**
 * The raw text of a ticket's two editable fields.
 *
 * The text is held verbatim rather than re-derived from the parsed array on every keystroke: a
 * trailing empty line the Commander is still typing must not be swallowed, and `splitLines` would do
 * exactly that.
 */
type DagText = Record<string, { verify_cmds: string; owned_paths: string }>;

/** Stage 2, in progress or awaiting the Commander's decision. */
function StageTwoReview({
  client,
  brief,
  round,
  cards,
}: {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  cards: AttentionCard[];
}): ReactElement {
  const [pending, setPending] = useState<StageTwoTransition | null>(null);
  const hubSubstate = brief.stage2_substate;
  const hubRound = brief.active_round;

  // The Hub is the authority: the moment its own record moves (over SSE, or on the next snapshot),
  // the local expectation is dropped and the Hub's sub-state is what the screen reads.
  useEffect(() => {
    setPending(null);
  }, [hubSubstate, hubRound]);

  const substate = pending?.substate ?? hubSubstate;
  const activeRound = pending?.round ?? hubRound;
  const report = round?.comparison_report ?? null;
  const gate = cards.find((card) => card.kind === "stage2_spec_gate") ?? null;
  const recovery = cards.find((card) => card.kind === "degraded_recovery") ?? null;

  return (
    <section className="stage2" aria-labelledby="stage2-title">
      <h2 id="stage2-title">Stage 2 · Proposal review</h2>
      <p data-testid="stage2-state">
        Round {activeRound} · {stage2SubstateLabel(substate)}
      </p>
      {substate === "failed_degraded" ? (
        <DegradedRecovery client={client} round={activeRound} card={recovery} onDecided={setPending} />
      ) : (substate === "worker_exploring" || substate === "worker_comparing") &&
        recovery !== null ? (
        <Stage2SessionRecovery
          client={client}
          round={activeRound}
          substate={substate}
          card={recovery}
        />
      ) : report !== null && substate === "wait_decision" ? (
        <ReportPanel
          client={client}
          report={report}
          round={activeRound}
          gate={gate}
          onDecided={setPending}
        />
      ) : substate === "spec_frozen" ? (
        <p className="hint">The spec is frozen; the ticket DAG is dispatching.</p>
      ) : (
        <p className="hint">
          Round {activeRound} is running: {stage2SubstateLabel(substate).toLowerCase()}. The proposals
          appear here the moment the Hub has a comparison report.
        </p>
      )}
    </section>
  );
}

/** The conclusion-first review of one `ComparisonReport`. */
function ReportPanel({
  client,
  report,
  round,
  gate,
  onDecided,
}: {
  client: PanelClient;
  report: ComparisonReport;
  round: number;
  gate: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
}): ReactElement {
  const [open, setOpen] = useState(false);
  const [answers, setAnswers] = useState<Record<string, string>>({});
  const [dagText, setDagText] = useState<DagText>(() => dagToText(report.execution_plan));
  const [feedback, setFeedback] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const counts = realityCheckCounts(report);

  // A different report is a different round: nothing the Commander typed for the old one carries over.
  useEffect(() => {
    setAnswers({});
    setDagText(dagToText(report.execution_plan));
    setFeedback("");
  }, [report]);

  const draft = textToDag(report.execution_plan, dagText);
  const problems = validateTicketDag(draft);
  const unansweredMandatory = report.open_questions.filter(
    (question) => question.mandatory && answers[question.question_id] === undefined,
  );
  const blocker =
    gate === null
      ? "This round has no open spec-gate card to resolve."
      : unansweredMandatory.length > 0
        ? `Answer ${unansweredMandatory.length} open question${unansweredMandatory.length === 1 ? "" : "s"} to freeze the spec.`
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
    <div className="report">
      <RealityCheckBar report={report} counts={counts} />

      <h3>Synthesized proposal</h3>
      <ProposalView body={report.synthesized_proposal} />

      <h3>Adopted from MCP</h3>
      <ul className="adopted">
        {report.adopted_from_mcp.map((idea) => (
          <li key={idea.idea}>
            <strong>{idea.idea}</strong>
            <p>{idea.rationale}</p>
          </li>
        ))}
      </ul>

      <h3>Rejected from MCP</h3>
      <ul className="rejected">
        {report.rejected_from_mcp.map((idea) => (
          <li key={idea.idea}>
            <strong>{idea.idea}</strong>
            <p>{idea.reason}</p>
            <code>{idea.code_reference}</code>
          </li>
        ))}
      </ul>

      <OpenQuestionPicker
        questions={report.open_questions}
        answers={answers}
        onAnswer={(questionId, answer) =>
          setAnswers((current) => ({ ...current, [questionId]: answer }))
        }
      />

      <TicketDagEditor draft={draft} text={dagText} onChange={setDagText} />

      <h3>Raw proposals</h3>
      <button
        type="button"
        aria-expanded={open}
        aria-controls="raw-proposals"
        onClick={() => setOpen((expanded) => !expanded)}
      >
        {open ? "Hide raw proposals" : "Show raw proposals"}
      </button>
      {open && (
        <div id="raw-proposals" className="raw-proposals" role="region" aria-label="Raw proposals">
          <section aria-label="Worker proposal">
            <h4>WorkerProposal</h4>
            <ProposalView body={report.worker_proposal} />
          </section>
          <section aria-label="MCP proposal">
            <h4>McpProposal</h4>
            {report.mcp_proposal === null || report.mcp_proposal === undefined ? (
              <p>No external proposal was kept for this round (a degraded or fast-track round).</p>
            ) : (
              <ProposalView body={report.mcp_proposal} />
            )}
          </section>
          {report.mcp_steelman_strengths.length > 0 && (
            <section aria-label="MCP steelman strengths">
              <h4>Why the external proposal was worth reading</h4>
              <ul>
                {report.mcp_steelman_strengths.map((strength) => (
                  <li key={strength}>{strength}</li>
                ))}
              </ul>
            </section>
          )}
        </div>
      )}

      <h3>Decision</h3>
      <button type="button" onClick={() => void approve()} disabled={!canApprove || busy !== null}>
        {busy === CARD_OPTION_APPROVE_AND_FREEZE ? "Freezing…" : "Approve & Freeze Spec"}
      </button>
      {blocker !== null && (
        <p className="gate" data-testid="approve-gate">
          {blocker}
        </p>
      )}

      <h4>Send the round back</h4>
      <label htmlFor="stage2-feedback">Feedback for the next round</label>
      <textarea
        id="stage2-feedback"
        name="stage2-feedback"
        value={feedback}
        onChange={(event) => setFeedback(event.target.value)}
      />
      <button
        type="button"
        disabled={cannotDecide || feedback.trim() === ""}
        onClick={() =>
          void decide(
            CARD_OPTION_REJECT_AND_RE_EXPLORE,
            { note: feedback.trim() },
            { round: round + 1, substate: "worker_exploring" },
          )
        }
      >
        Reject & Re-Explore (Round + 1)
      </button>
      {canRefineMcp && (
        <button
          type="button"
          disabled={cannotDecide || feedback.trim() === ""}
          onClick={() =>
            void decide(
              CARD_OPTION_REFINE_MCP_SOLUTION,
              { note: feedback.trim() },
              { round: round + 1, substate: "mcp_solving" },
            )
          }
        >
          Refine MCP Solution (Round + 1)
        </button>
      )}
      {error !== null && <p role="alert">{error}</p>}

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
}

/**
 * The `FailedDegraded` recovery banner.
 *
 * The round cannot move on its own here, so the two legal moves are one click each: re-submit the
 * round to `solution-mcp` (`retry_mcp`), or abandon the blind proposal and let the Worker compare its
 * own proposal alone (`degrade_to_single_proposal`).
 */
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
    <div className="degraded" role="alert">
      <h3>Degraded recovery</h3>
      <p>
        {card?.question ??
          "The external solution-mcp proposal is unavailable for this round, and its recovery card has not reached the console yet."}
      </p>
      <button
        type="button"
        disabled={card === null || busy !== null}
        onClick={() => void recover(CARD_OPTION_RETRY_MCP, "mcp_solving")}
      >
        {busy === CARD_OPTION_RETRY_MCP ? "Retrying…" : "Retry MCP"}
      </button>
      <button
        type="button"
        disabled={card === null || busy !== null}
        onClick={() => void recover(CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL, "worker_comparing")}
      >
        Degrade to Single Proposal
      </button>
      {error !== null && <p role="alert">{error}</p>}
    </div>
  );
}

/**
 * Recovery banner for a failed Stage 2 Worker session (`worker_exploring` or `worker_comparing`).
 *
 * When a Worker session crashes during exploration or comparison, the Hub keeps `stage2_substate`
 * on the interrupted phase and opens a `degraded_recovery` card offering
 * `CARD_OPTION_RETRY_STAGE2_SESSION`. Rendering it here ensures the Commander sees the failure and
 * can re-dispatch the Stage 2 session rather than staring at a misleading "running" banner.
 */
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
    <div className="degraded" role="alert" data-testid="stage2-session-recovery">
      <h3>Stage 2 session recovery</h3>
      <p>{card.question}</p>
      <button
        type="button"
        disabled={busy || alreadyRetried}
        onClick={() => void retrySession()}
      >
        {busy ? "Retrying…" : (retryOption?.label ?? "Retry Stage 2 Session")}
      </button>
      {alreadyRetried && (
        <p role="status" data-testid="stage2-retry-status">
          Retry dispatched for Round {round} ({stage2SubstateLabel(substate).toLowerCase()}) —
          waiting for the Worker to resume.
        </p>
      )}
      {error !== null && <p role="alert">{error}</p>}
    </div>
  );
}

/** The reality-check stat bar: the first thing a Commander reads. */
function RealityCheckBar({
  report,
  counts,
}: {
  report: ComparisonReport;
  counts: Record<RealityVerdict, number>;
}): ReactElement {
  return (
    <ul className="stats" aria-label="Reality check summary">
      <li data-testid="stat-verified">
        Verified <strong>{counts.verified}</strong>
      </li>
      <li data-testid="stat-conflict">
        Conflict <strong>{counts.conflict}</strong>
      </li>
      <li data-testid="stat-infeasible">
        Infeasible <strong>{counts.infeasible}</strong>
      </li>
      {counts.missing_dep > 0 && (
        <li data-testid="stat-missing-dep">
          Missing dep <strong>{counts.missing_dep}</strong>
        </li>
      )}
      <li data-testid="stat-adopted">
        Adopted from MCP <strong>{report.adopted_from_mcp.length}</strong>
      </li>
      <li data-testid="stat-open-questions">
        Open questions <strong>{report.open_questions.length}</strong>
      </li>
    </ul>
  );
}

/** One proposal, rendered the same way wherever it appears. */
function ProposalView({ body }: { body: ProposalBody }): ReactElement {
  return (
    <div className="proposal">
      <p>{body.understanding}</p>
      <p>{body.interface_and_data_flow}</p>
      <p>{body.ux_or_interaction_design}</p>
      <h5>Architecture changes</h5>
      <ul>
        {body.architecture_changes.map((change) => (
          <li key={change}>{change}</li>
        ))}
      </ul>
      <h5>Assumptions</h5>
      <ul>
        {body.assumptions.map((assumption) => (
          <li key={assumption.statement}>
            {assumption.statement} <em>({assumption.provenance})</em>
          </li>
        ))}
      </ul>
      <h5>Risks and mitigations</h5>
      <ul>
        {body.risks_and_mitigations.map((entry) => (
          <li key={entry.risk}>
            {entry.risk} — {entry.mitigation}
          </li>
        ))}
      </ul>
      <p>
        Estimated scope: {body.estimated_scope.complexity} ·{" "}
        {body.estimated_scope.estimated_ticket_count} ticket(s) ·{" "}
        {body.estimated_scope.modules_touched.join(", ")}
      </p>
    </div>
  );
}

/**
 * The `open_questions` selectors.
 *
 * Every question is a single-choice decision; `mandatory` marks the ones the Hub refuses a frozen
 * spec without. Only mandatory questions gate `Approve & Freeze Spec`; optional questions may be
 * left unanswered or answered and included in the freeze payload.
 */
function OpenQuestionPicker({
  questions,
  answers,
  onAnswer,
}: {
  questions: OpenQuestion[];
  answers: Record<string, string>;
  onAnswer: (questionId: string, answer: string) => void;
}): ReactElement | null {
  if (questions.length === 0) return null;
  const hasMandatory = questions.some((question) => question.mandatory);
  const hasOptional = questions.some((question) => !question.mandatory);
  return (
    <>
      <h3>Open questions</h3>
      <p className="hint">
        {hasMandatory && hasOptional
          ? "Answer every required question to freeze the spec; optional questions may be left unanswered or selected now."
          : hasMandatory
            ? "Answer every required question to freeze the spec."
            : "All open questions below are optional; select any preferences or freeze the spec directly."}
      </p>
      {questions.map((question) => (
        <fieldset className="question" key={question.question_id}>
          <legend>
            {question.question}
            {question.mandatory ? (
              <span className="mandatory"> (required)</span>
            ) : (
              <span className="optional"> (optional)</span>
            )}
          </legend>
          {question.options.map((option) => (
            <label key={option}>
              <input
                type="radio"
                name={question.question_id}
                value={option}
                checked={answers[question.question_id] === option}
                onChange={() => onAnswer(question.question_id, option)}
              />
              {option}
            </label>
          ))}
        </fieldset>
      ))}
    </>
  );
}

/** The `TicketDAGDraft` preview, with `verify_cmds` and `owned_paths` editable in place. */
function TicketDagEditor({
  draft,
  text,
  onChange,
}: {
  draft: TicketDAGDraft;
  text: DagText;
  onChange: (next: DagText) => void;
}): ReactElement {
  function edit(
    ticketId: string,
    field: "verify_cmds" | "owned_paths",
    value: string,
  ): void {
    const current = text[ticketId] ?? { verify_cmds: "", owned_paths: "" };
    onChange({ ...text, [ticketId]: { ...current, [field]: value } });
  }

  return (
    <>
      <h3>Ticket DAG draft</h3>
      <p className="hint">One entry per line. Edits travel with the approval, not before it.</p>
      <table className="ticket-dag">
        <thead>
          <tr>
            <th scope="col">Ticket</th>
            <th scope="col">Objective</th>
            <th scope="col">Depends on</th>
            <th scope="col">Verify commands</th>
            <th scope="col">Owned paths</th>
          </tr>
        </thead>
        <tbody>
          {draft.tickets.map((ticket) => (
            <tr key={ticket.ticket_id}>
              <th scope="row">{ticket.ticket_id}</th>
              <td>{ticket.title}</td>
              <td>{ticket.depends_on.length === 0 ? "—" : ticket.depends_on.join(", ")}</td>
              <td>
                <textarea
                  aria-label={`${ticket.ticket_id} verify_cmds`}
                  value={text[ticket.ticket_id]?.verify_cmds ?? ""}
                  onChange={(event) =>
                    edit(ticket.ticket_id, "verify_cmds", event.target.value)
                  }
                />
              </td>
              <td>
                <textarea
                  aria-label={`${ticket.ticket_id} owned_paths`}
                  value={text[ticket.ticket_id]?.owned_paths ?? ""}
                  onChange={(event) => edit(ticket.ticket_id, "owned_paths", event.target.value)}
                />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}

/** The verbatim text of a draft's editable fields, as the editor holds it. */
function dagToText(draft: TicketDAGDraft): DagText {
  const text: DagText = {};
  for (const ticket of draft.tickets) {
    text[ticket.ticket_id] = {
      verify_cmds: ticket.verify_cmds.join("\n"),
      owned_paths: ticket.owned_paths.join("\n"),
    };
  }
  return text;
}

/**
 * The draft the Commander has edited: `plan` supplies everything the editor does not touch, and the
 * two text fields supply what it does.
 */
function textToDag(plan: TicketDAGDraft, text: DagText): TicketDAGDraft {
  return {
    ...plan,
    tickets: plan.tickets.map((ticket) => {
      const edited = text[ticket.ticket_id];
      if (edited === undefined) return ticket;
      return {
        ...ticket,
        verify_cmds: splitLines(edited.verify_cmds),
        owned_paths: splitLines(edited.owned_paths),
      };
    }),
  };
}

/**
 * The structural defects an in-place edit can introduce, checked before the Hub is asked.
 *
 * These mirror the first checks of `TicketDAGDraft::validate` (`crates/panel-protocol/src/dag.rs`) —
 * duplicates, unknown dependencies, cycles, and a ticket that lost its verification gate or its
 * modification boundary — so the Commander gets the answer while typing instead of after a freeze.
 * The one rule missing here is the concurrent `owned_paths` glob-overlap test: matching globs is the
 * protocol's, and re-implementing it in the console would be a second, drifting authority.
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
 *
 * `RealityVerdict` has a fourth case — `missing_dep` — that the spec's stat bar does not name, so it
 * is counted (nothing is dropped) and rendered only when it is non-zero.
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
