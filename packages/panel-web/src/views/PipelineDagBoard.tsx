/**
 * The Stage 3 Ticket DAG Board and the Stage 4 acceptance console.
 *
 * # What it renders, and from where
 *
 * `docs/specs/m5-panel-web.md` §Solution §4 asks for two things on one screen and this file is both:
 *
 * * **Stage 3.** The frozen `TicketDAGDraft` as layers — layer `k` holds every ticket whose deepest
 *   dependency sits in layer `k - 1` — each node carrying its live `TicketStatus`
 *   (`Pending → Ready → Running → VerifyingTicket (Phase A) → MergingIntegration (Phase B) →
 *   Succeeded`, plus `Blocked` / `Failed`), its auto-repair count, and a marker on the ticket
 *   currently holding the `IntegrationMergeLock`.
 * * **Stage 4.** Once the Hub opens the `Stage4SignOff` card, the sanitized `AcceptanceBundle` —
 *   `git diff --stat` file table, `ContractDiffSummary` public signature changes, and every ticket
 *   and global `VerifyReport` command exit code — with the one action that matters:
 *   `Sign-off & Merge`.
 *
 * # What comes from the store, and what comes from a read
 *
 * The ticket states, the DAG and the sign-off card are the **live** store's
 * (`api/sse_store.ts`): a `ticket_status_changed` frame moves a node, and the Hub drops the card from
 * the inbox on resolve. Two facts are persisted by the Hub and read from it rather than streamed, so
 * the board takes them as inputs instead of inventing a wire shape (see `api/events.ts`, which
 * refuses the same guess):
 *
 * * **The `AcceptanceBundle` itself** — the bundle is `briefs.acceptance_bundle_json`, read through
 *   `GET /api/v1/briefs/{brief_id}/acceptance-bundle` (`panel_hub::web_api::acceptance_bundle_route`).
 *   The shell reads it for the requirement on screen and hands it over as `bundle`; until it arrives
 *   (or when the brief has no bundle) the board shows what the sign-off card's question carries and
 *   says so, rather than rendering an empty table that would look like "nothing changed".
 * * **`retry_count`** — the Hub's persisted `tickets.retry_count`
 *   (`panel_hub::web_api::TicketResponse::retry_count`), carried on the ticket row itself. The board
 *   renders that number and never a count of its own; the Hub writes it from the repair count the
 *   Worker reports on each Phase A/B retry edge, so the number counts repairs that happened
 *   (`docs/adr/0008` §2).
 * * **`IntegrationMergeLock` holder** needs no input: only one ticket can be in
 *   `MergingIntegration` at a time, because Phase B runs under that lock
 *   (`GLOSSARY.md` §4), so the ticket in that state *is* the holder.
 *
 * # No source code, ever
 *
 * Everything here is a path, a statistic, a signature or an exit code — the console never renders
 * implementation bodies (`docs/specs/m5-panel-web.md` §"Zero Source Code Guarantee in UI").
 */
import { useState } from "react";
import type { ReactElement } from "react";

import type { AcceptanceBundle, AttentionCard, AttentionOption, VerifyReport } from "../api/client";
import type { PanelClient } from "../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  type ResolveCardRequest,
  type TicketResponse,
} from "../api/hub_rest";
import type { PanelState } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { messageOf } from "../lib/format";

/**
 * Re-exported M1-generated Stage 4 option constants (`panel_protocol::CARD_OPTION_CONSTANTS`,
 * ADR-0008 §7). `ACCEPT_AND_MERGE_OPTION` is retained as a backwards-compatible alias.
 */
export { CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG };
export const ACCEPT_AND_MERGE_OPTION = CARD_OPTION_ACCEPT_AND_MERGE;

/** What the board needs. */
export interface PipelineDagBoardProps {
  /** The live store snapshot: projects, briefs, tickets and the open cards. */
  state: PanelState;
  /**
   * The requirement on screen, chosen in the shell's requirement picker (`App.tsx`); the first brief
   * the snapshot holds when omitted. One picker for the whole console, in the shell, so the Spec
   * Studio and the board cannot disagree about which requirement is being reviewed.
   */
  briefId?: string;
  /** The REST client the Stage 4 sign-off goes through. */
  client?: PanelClient;
  /**
   * The sanitized `AcceptanceBundle` to review, as the shell read it from the Hub for this brief. An
   * absent bundle means "not offered yet", which the board says explicitly (see the module docs).
   */
  bundle?: AcceptanceBundle | null;
}

/** The DAG board. */
export function PipelineDagBoard({
  state,
  briefId,
  client,
  bundle = null,
}: PipelineDagBoardProps): ReactElement {
  const briefs = Object.values(state.briefsById).sort((a, b) =>
    a.brief_id.localeCompare(b.brief_id),
  );
  const activeBriefId = briefId ?? briefs[0]?.brief_id;
  const brief = activeBriefId === undefined ? undefined : state.briefsById[activeBriefId];
  const tickets = activeBriefId === undefined ? [] : Object.values(state.ticketsByBriefId[activeBriefId] ?? {});
  const layers = dagLayers(tickets);
  const lockHolder = tickets.find((ticket) => ticket.status === "merging_integration");
  const projectId = brief?.project_id;
  const project = projectId === undefined ? undefined : state.projectsById[projectId];

  return (
    <section className="dag-board" aria-labelledby="dag-board-title">
      <header className="dag-board-header">
        <h2 id="dag-board-title">Pipeline</h2>
        {project !== undefined && (
          <p>
            {project.name} · stage <span data-testid="project-stage">{project.current_stage}</span>
          </p>
        )}
        {brief !== undefined && <p>{brief.requirement.title}</p>}
        <p data-testid="merge-lock">
          IntegrationMergeLock:{" "}
          {lockHolder === undefined ? (
            "free"
          ) : (
            <strong>held by {lockHolder.ticket_id}</strong>
          )}
        </p>
      </header>

      {tickets.length === 0 ? (
        <p>No ticket DAG has been frozen yet.</p>
      ) : (
        <div className="dag-layers">
          {layers.map((layer, depth) => (
            <section
              key={depth}
              className="dag-layer"
              data-testid={`dag-layer-${depth}`}
              aria-label={`Layer ${depth}`}
            >
              <h3>Layer {depth}</h3>
              <ul>
                {layer.map((ticket) => (
                  <TicketNode
                    key={ticket.ticket_id}
                    ticket={ticket}
                    holdsMergeLock={lockHolder?.ticket_id === ticket.ticket_id}
                  />
                ))}
              </ul>
            </section>
          ))}
        </div>
      )}

      <Stage4Review card={signOffCardFor(state, activeBriefId)} bundle={bundle} client={client} />
    </section>
  );
}

/** One ticket in the DAG. */
function TicketNode({
  ticket,
  holdsMergeLock,
}: {
  ticket: TicketResponse;
  holdsMergeLock: boolean;
}): ReactElement {
  return (
    <li
      className={`ticket ticket-${ticket.status}`}
      data-testid={`ticket-node-${ticket.ticket_id}`}
      data-ticket-id={ticket.ticket_id}
    >
      <strong>{ticket.spec.title}</strong> <code>{ticket.ticket_id}</code>
      <span className="status-badge" data-testid={`ticket-status-${ticket.ticket_id}`}>
        {ticketStatusLabel(ticket.status)}
      </span>
      <span className="retries" data-testid={`ticket-retries-${ticket.ticket_id}`}>
        retry {ticket.retry_count} / {ticket.spec.max_verify_retries}
      </span>
      {holdsMergeLock && (
        <span className="merge-lock" data-testid={`ticket-lock-${ticket.ticket_id}`}>
          IntegrationMergeLock
        </span>
      )}
      {ticket.depends_on.length > 0 && (
        <span className="depends-on">after {ticket.depends_on.join(", ")}</span>
      )}
    </li>
  );
}

/** The Stage 4 review: the bundle, the target branch, and both acceptance actions. */
function Stage4Review({
  card,
  bundle,
  client,
}: {
  card: AttentionCard | undefined;
  bundle: AcceptanceBundle | null;
  client: PanelClient | undefined;
}): ReactElement | null {
  const [targetBranch, setTargetBranch] = useState("main");
  const [signingOffOption, setSigningOffOption] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  if (card === undefined) return null;
  // A stable local binding: the async handler below closes over it, and a narrowed parameter is not
  // narrowed inside a callback.
  const signOffCard = card;

  // The Hub owns which options a card offers. For example, a Stage 4 merge-conflict recovery card
  // offers `accept_and_tag` without `accept_and_merge`, so each button honours its own option.
  const mergeOption = signOffCard.options.find(
    (option) => option.option_id === CARD_OPTION_ACCEPT_AND_MERGE,
  );
  const tagOption = signOffCard.options.find(
    (option) => option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
  );
  const busy = signingOffOption !== null;
  const trimmedBranch = targetBranch.trim();
  const canMerge = client !== undefined && mergeOption !== undefined && trimmedBranch !== "";
  const canTag = client !== undefined && tagOption !== undefined;

  async function finalizeWith(option: AttentionOption): Promise<void> {
    if (client === undefined) return;
    setSigningOffOption(option.option_id);
    setNote(null);
    setError(null);
    const body: ResolveCardRequest = {
      chosen_option_id: option.option_id,
      ...(trimmedBranch === "" ? {} : { target_branch: trimmedBranch }),
    };
    try {
      await client.resolveCard(signOffCard.card_id, body);
      const subject = signOffCard.title.split(": ")[1] ?? signOffCard.title;
      setNote(
        option.option_id === CARD_OPTION_ACCEPT_AND_TAG
          ? `Accepted & tagged ${subject} — the Hub is archiving the integration branch.`
          : `Signed off ${subject} — the Hub is landing the integration branch into ${trimmedBranch || "main"}.`,
      );
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSigningOffOption(null);
    }
  }

  return (
    <section className="stage4" data-testid="stage4" aria-labelledby="stage4-title">
      <h3 id="stage4-title">Stage 4 acceptance</h3>

      {bundle === null ? (
        <div data-testid="bundle-pending">
          <p>{card.question}</p>
          <p className="bundle-pending-note">
            The Hub has no AcceptanceBundle for this requirement yet, so the file statistics, contract
            signature diffs and command exit codes are not on screen; the sign-off card summarises
            them above, and the bundle renders here the moment the Hub has one.
          </p>
        </div>
      ) : (
        <BundleReview bundle={bundle} />
      )}

      <div className="stage4-controls">
        <div className="stage4-branch">
          <label htmlFor="stage4-target-branch">Target branch</label>
          <input
            id="stage4-target-branch"
            name="target-branch"
            type="text"
            value={targetBranch}
            disabled={busy}
            onChange={(event) => setTargetBranch(event.target.value)}
          />
        </div>
        <div className="stage4-actions">
          <button
            type="button"
            disabled={!canMerge || busy}
            onClick={() => {
              if (mergeOption !== undefined) void finalizeWith(mergeOption);
            }}
          >
            {signingOffOption === CARD_OPTION_ACCEPT_AND_MERGE ? "Signing off…" : "Sign-off & Merge"}
          </button>
          <button
            type="button"
            disabled={!canTag || busy}
            onClick={() => {
              if (tagOption !== undefined) void finalizeWith(tagOption);
            }}
          >
            {signingOffOption === CARD_OPTION_ACCEPT_AND_TAG ? "Archiving…" : "Accept & Tag"}
          </button>
        </div>
        {client !== undefined && mergeOption === undefined && tagOption === undefined && (
          <p className="hint" data-testid="sign-off-unavailable">
            This card offers neither <code>{CARD_OPTION_ACCEPT_AND_MERGE}</code> nor{" "}
            <code>{CARD_OPTION_ACCEPT_AND_TAG}</code>, so the console cannot finalize from here.
          </p>
        )}
      </div>
      {note !== null && (
        <p role="status" data-testid="sign-off-note">
          {note}
        </p>
      )}
      {error !== null && <p role="alert" data-testid="sign-off-error">{error}</p>}
    </section>
  );
}

/** The sanitized bundle: what changed, what it changed in public, and what proved it. */
function BundleReview({ bundle }: { bundle: AcceptanceBundle }): ReactElement {
  return (
    <div className="bundle">
      <p>
        <code>{bundle.integration_branch}</code> at <code>{bundle.head_commit_sha}</code> —{" "}
        {bundle.ticket_reports.length} ticket report(s), {bundle.file_diffs.length} changed file(s).
      </p>

      <h4>Files changed</h4>
      <table data-testid="bundle-files">
        <thead>
          <tr>
            <th scope="col">Path</th>
            <th scope="col">Additions</th>
            <th scope="col">Deletions</th>
          </tr>
        </thead>
        <tbody>
          {bundle.file_diffs.map((file) => (
            <tr key={file.path} data-testid={`file-stat-${file.path}`}>
              <td>{file.path}</td>
              <td>+{file.additions}</td>
              <td>−{file.deletions}</td>
            </tr>
          ))}
        </tbody>
      </table>

      <h4>Public contract changes</h4>
      {bundle.contract_diffs.length === 0 ? (
        <p>No public trait, interface or signature changed.</p>
      ) : (
        <table data-testid="bundle-contracts">
          <thead>
            <tr>
              <th scope="col">Contract</th>
              <th scope="col">Change</th>
              <th scope="col">Signature</th>
            </tr>
          </thead>
          <tbody>
            {bundle.contract_diffs.map((diff, index) => (
              <tr key={`${diff.path}-${diff.item_path}`} data-testid={`contract-diff-${index}`}>
                <td>
                  {diff.path} · {diff.item_path}
                </td>
                <td>{diff.change}</td>
                <td>
                  {diff.before_signature ?? "—"} → {diff.after_signature ?? "—"}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <h4>Verification</h4>
      <div data-testid="bundle-reports">
        {[...bundle.ticket_reports, bundle.global_verify_report].map((report) => (
          <VerifyReportTable key={`${report.ticket_id ?? "global"}-${report.phase}`} report={report} />
        ))}
      </div>
    </div>
  );
}

/**
 * One `VerifyReport`: the commands that ran, what each exited with, and an accessible disclosure
 * element for the command's `log_tail` (ADR-0008 §6).
 */
function VerifyReportTable({ report }: { report: VerifyReport }): ReactElement {
  const key = report.ticket_id ?? "global";
  return (
    <table className="verify-report" data-testid={`verify-report-${key}-${report.phase}`}>
      <caption>
        {report.ticket_id ?? "Global acceptance"} · {phaseLabel(report.phase)} ·{" "}
        {report.passed ? "passed" : "failed"}
      </caption>
      <thead>
        <tr>
          <th scope="col">Command</th>
          <th scope="col">Exit code</th>
          <th scope="col">Duration</th>
          <th scope="col">Log tail</th>
        </tr>
      </thead>
      <tbody>
        {report.results.map((result, index) => (
          <tr key={`${result.command}-${index}`} data-testid={`verify-result-${key}-${index}`}>
            <td data-testid={`verify-command-${key}-${index}`}>{result.command}</td>
            <td data-testid={`verify-exit-${key}-${index}`}>{result.exit_code}</td>
            <td>{formatDuration(result.duration_ms)}</td>
            <td>
              {result.log_tail === "" ? (
                "—"
              ) : (
                <details className="log-tail" data-testid={`verify-log-${key}-${index}`}>
                  <summary>View log tail</summary>
                  <pre>{result.log_tail}</pre>
                </details>
              )}
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

// ---------------------------------------------------------------------------
// Derivations
// ---------------------------------------------------------------------------

/**
 * The frozen DAG as dependency layers: layer `0` holds the tickets nothing blocks, layer `k` holds
 * the tickets whose deepest dependency is in layer `k - 1`.
 *
 * Declaration order is preserved inside a layer, because that is the order the Commander approved in
 * the Spec Studio. Two inputs are handled rather than trusted: a dependency the DAG does not
 * contain (a hand-edited draft) imposes no layer, and a cycle — which
 * `TicketDAGDraft::validate` refuses upstream, but a console must not hang on — is broken at the
 * ticket that closes it, which then sits in layer `0`.
 */
export function dagLayers(tickets: readonly TicketResponse[]): TicketResponse[][] {
  const byId = new Map(tickets.map((ticket) => [ticket.ticket_id, ticket]));
  const depths = new Map<string, number>();
  const open = new Set<string>();

  const depthOf = (ticketId: string): number => {
    const known = depths.get(ticketId);
    if (known !== undefined) return known;
    const ticket = byId.get(ticketId);
    if (ticket === undefined) return -1;
    if (open.has(ticketId)) return -1;
    open.add(ticketId);
    let deepest = -1;
    for (const dependency of ticket.depends_on) {
      deepest = Math.max(deepest, depthOf(dependency));
    }
    open.delete(ticketId);
    depths.set(ticketId, deepest + 1);
    return deepest + 1;
  };

  const layers: TicketResponse[][] = [];
  for (const ticket of tickets) {
    const depth = depthOf(ticket.ticket_id);
    const layer = layers[depth] ?? [];
    layer.push(ticket);
    layers[depth] = layer;
  }
  return layers;
}

/** The label a `TicketStatus` carries in the console, using the glossary's names. */
export function ticketStatusLabel(status: TicketResponse["status"]): string {
  switch (status) {
    case "pending":
      return "Pending";
    case "ready":
      return "Ready";
    case "running":
      return "Running";
    case "verifying_ticket":
      return "VerifyingTicket (Phase A)";
    case "merging_integration":
      return "MergingIntegration (Phase B)";
    case "succeeded":
      return "Succeeded";
    case "blocked":
      return "Blocked";
    case "failed":
      return "Failed";
  }
}

/** The newest open Stage 4 sign-off or finalize-recovery card of `briefId`. */
function signOffCardFor(state: PanelState, briefId: string | undefined): AttentionCard | undefined {
  return selectOpenCards(state)
    .filter(
      (card) =>
        (card.kind === "stage4_sign_off" ||
          card.options.some(
            (option) =>
              option.option_id === CARD_OPTION_ACCEPT_AND_MERGE ||
              option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
          )) &&
        (briefId === undefined || card.brief_id === briefId),
    )
    .sort((a, b) => b.created_at_ms - a.created_at_ms)[0];
}

/** `Phase A` / `Phase B` / `Global acceptance`. */
function phaseLabel(phase: VerifyReport["phase"]): string {
  switch (phase) {
    case "phase_a":
      return "Phase A";
    case "phase_b":
      return "Phase B";
    case "global_acceptance":
      return "Global acceptance";
  }
}

/**
 * A command's runtime, in the shape a Commander scans (`1.2 s`, `42 s`).
 *
 * Deliberately not `lib/format.ts`'s `compactAge`: that ladder is for *ages* (seconds floored to
 * `min`/`h`/`d`, because nobody reads a card's wait to 100 ms), while a `VerifyReport` duration is a
 * measurement where `1.2 s` versus `42 s` is the interesting part. Different unit, different
 * consumer — this is the second and last duration formatter in the console.
 */
function formatDuration(durationMs: number): string {
  if (durationMs < 1_000) return `${durationMs} ms`;
  const seconds = durationMs / 1_000;
  if (seconds < 60) return `${seconds.toFixed(1)} s`;
  return `${Math.round(seconds)} s`;
}
