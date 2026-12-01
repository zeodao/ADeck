/**
 * The Attention Inbox: the console's landing view.
 *
 * `docs/specs/m5-panel-web.md` §Solution §2 and ticket M5-T2 spell the contract out, and this file
 * is where each clause is *decided*:
 *
 * * **Order is the Hub's, not the view's.** `selectOpenCards` (`api/sse_store.ts`) is the console's
 *   one ranking rule — descending `priority_score`, then the longest wait, then the card id — and it
 *   mirrors `attention_ranker::AttentionRanker::rank`. Re-sorting here would be a second opinion
 *   about ROI, so the view renders that selector's answer as it is; even "open" is the selector's
 *   rule rather than a second filter here.
 * * **Quick Batch membership is the Hub's answer too.** `GET /api/v1/attention-inbox` returns the
 *   groups, because eligibility is a router fact (`web_api::is_batchable`) rather than something the
 *   browser may re-derive from `tier` and `batch_group_id`; the view joins each group to the open
 *   cards it names and renders nothing for a group whose members have all left.
 * * **Quick Batch option selection.** A batch defaults to the group's common recommended option,
 *   while allowing the Commander to switch to any shared option in the group and inspect each
 *   member card's question summary before resolving.
 * * **The leverage badge is the card's own count.** `priority.downstream_blocked_count` is the
 *   `N_downstream` term of the score ([ADR 0005](../../../../docs/adr/0005-attention-score-is-an-additive-weighted-sum.md)),
 *   so the badge the Commander reads is the same number that ranked the card.
 * * **The wait age is computed, not stored.** ADR 0005 makes wait age `now - created_at_ms` and
 *   explicitly not a column, so the view derives it from the card and an injected clock, refreshed
 *   periodically so quiet views stay current.
 * * **Cross-pane inspection.** Brief- and ticket-scoped cards offer an `"Inspect"` button that
 *   jumps straight to `SpecStudio` or `PipelineDagBoard` scoped to that card's project and brief.
 * * **Removal is the store's, and instant.** `applyEvent` deletes a card on
 *   `attention_card_resolved` / `attention_card_superseded`, so a card whose Stage 2 round was
 *   superseded leaves the DOM on the frame, with no reload and no view-side bookkeeping.
 *
 * No domain type is declared here: `AttentionCard`, `AttentionOption` and the rest come from M1's
 * generated declarations through `api/client.ts`.
 *
 * @see docs/specs/m5-panel-web.md §"Implementation Decisions §2. View Component Contracts"
 */
import { useState } from "react";
import type { ReactElement } from "react";

import type { PanelClient } from "../api/client";
import type { AttentionCard, AttentionKind, AttentionOption } from "../api/client";
import { CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG } from "../api/hub_rest";
import type { PanelState } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { formatWaitAge, messageOf } from "../lib/format";
import { useAgeTick } from "../lib/use_age_tick";

/** Detail panes an AttentionCard's "Inspect" action can jump to. */
export type InspectTargetPane = "spec-studio" | "pipeline-dag";

/** Whether `card` carries a Stage 4 acceptance/recovery option (`accept_and_merge` / `accept_and_tag`). */
export function isStage4OfferCard(card: AttentionCard): boolean {
  return (
    card.kind === "stage4_sign_off" ||
    card.options.some(
      (option) =>
        option.option_id === CARD_OPTION_ACCEPT_AND_MERGE ||
        option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
    )
  );
}

/** Which detail pane a card's "Inspect" action opens. */
export function targetPaneForCard(card: AttentionCard): InspectTargetPane {
  if (isStage4OfferCard(card)) return "pipeline-dag";
  switch (card.kind) {
    case "stage2_spec_gate":
    case "degraded_recovery":
      return "spec-studio";
    case "stage3_blocked_question":
    case "tier2_approval_gate":
    case "stage4_sign_off":
      return "pipeline-dag";
  }
}

/** The one batch a Commander may resolve in a single click. */
export interface QuickBatchGroup {
  /** The `batch_group_id` the Hub grouped these cards under. */
  batchGroupId: string;
  /** The group's members that are still open, in the Hub's inbox (priority) order. */
  cards: AttentionCard[];
}

/** What the inbox needs. */
export interface AttentionInboxProps {
  /** The live snapshot the shell reads from the state store. */
  state: PanelState;
  /** The REST client the Quick Batch decision goes through. */
  client: PanelClient;
  /** Clock for the wait ages, injected so a test reads a fixed "now". */
  now?: () => number;
  /** Jump from a brief/ticket-scoped card to its owning project, brief, and detail pane. */
  onInspectCard?: (
    projectId: string,
    briefId: string | null,
    targetPane: InspectTargetPane,
  ) => void;
}

/** The human name of each card kind, which is the stage the decision belongs to. */
const STAGE_TAGS: Record<AttentionKind, string> = {
  stage2_spec_gate: "Stage 2 · Spec gate",
  stage3_blocked_question: "Stage 3 · Blocked question",
  tier2_approval_gate: "Tier 2 · Approval gate",
  stage4_sign_off: "Stage 4 · Sign-off",
  degraded_recovery: "Recovery · Degraded",
};

/** The stage tag a card renders. */
export function stageTag(kind: AttentionKind): string {
  return STAGE_TAGS[kind];
}

/**
 * The unlock-leverage badge: the `N_downstream` the decision unblocks, which is also the dominant
 * term of the card's `priority_score`.
 */
export function unlockBadge(card: AttentionCard): string {
  const count = card.priority.downstream_blocked_count;
  return `Unlocks ${count} downstream ${count === 1 ? "ticket" : "tickets"}`;
}

/** The recommendation the Hub wrote into a card's question, e.g. ``agent recommends `Bulk insert` ``. */
const NAMED_RECOMMENDATION = /recommends?\s+`([^`]+)`/i;

/**
 * The option the inbox highlights for `card`.
 *
 * A named recommendation (Stage 3 asks carry the agent's own) wins when it matches an option;
 * otherwise the Hub's option order does, where every card builder writes its affirmative option
 * first. `null` only for a card the protocol should not build — one with no options at all.
 */
export function recommendedOption(card: AttentionCard): AttentionOption | null {
  const fallback = card.options[0];
  if (fallback === undefined) return null;

  const named = NAMED_RECOMMENDATION.exec(card.question)?.[1]?.trim().toLowerCase();
  if (named === undefined || named === "") return fallback;
  const match = card.options.find(
    (option) => option.option_id.toLowerCase() === named || option.label.toLowerCase() === named,
  );
  return match ?? fallback;
}

/** Options shared across every card in a homogeneous Quick Batch, preserving the first card's order. */
export function sharedBatchOptions(cards: readonly AttentionCard[]): AttentionOption[] {
  const first = cards[0];
  if (first === undefined) return [];
  if (cards.length === 1) return first.options;
  const otherOptionSets = cards
    .slice(1)
    .map((card) => new Set(card.options.map((option) => option.option_id)));
  const intersection = first.options.filter((option) =>
    otherOptionSets.every((set) => set.has(option.option_id)),
  );
  return intersection.length > 0 ? intersection : first.options;
}

/**
 * The Hub's Quick Batches, joined to the open cards each one names.
 *
 * A group whose members have all been resolved — or that names cards this snapshot never received —
 * is dropped rather than rendered empty, and no group the Hub did not send is invented.
 */
export function quickBatchGroups(state: PanelState): QuickBatchGroup[] {
  const byCardId = new Map(selectOpenCards(state).map((card) => [card.card_id, card]));
  const groups: QuickBatchGroup[] = [];
  for (const batch of state.quickBatches) {
    const cards: AttentionCard[] = [];
    for (const cardId of batch.card_ids) {
      const card = byCardId.get(cardId);
      if (card !== undefined) cards.push(card);
    }
    if (cards.length === 0) continue;
    groups.push({ batchGroupId: batch.batch_group_id, cards });
  }
  return groups;
}

/** The Attention Inbox. */
export function AttentionInbox({
  state,
  client,
  now = () => Date.now(),
  onInspectCard,
}: AttentionInboxProps): ReactElement {
  useAgeTick();

  const [excludedCardIds, setExcludedCardIds] = useState<readonly string[]>([]);
  const [batchOptionById, setBatchOptionById] = useState<Record<string, string>>({});
  const [pendingBatchId, setPendingBatchId] = useState<string | null>(null);
  const [pendingDecision, setPendingDecision] = useState<{
    cardId: string;
    optionId: string;
  } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<string | null>(null);

  const nowMs = now();
  const cards = selectOpenCards(state);
  const groups = quickBatchGroups(state);
  const batchedCardIds = new Set(groups.flatMap((group) => group.cards.map((card) => card.card_id)));

  function toggleMember(cardId: string, included: boolean): void {
    setExcludedCardIds((current) => {
      if (included) return current.filter((id) => id !== cardId);
      return current.includes(cardId) ? current : [...current, cardId];
    });
  }

  async function applyBatch(
    group: QuickBatchGroup,
    choice: AttentionOption | null,
    isDefaultOption: boolean,
  ): Promise<void> {
    if (choice === null) return;
    const excluded = group.cards
      .filter((card) => excludedCardIds.includes(card.card_id))
      .map((card) => card.card_id);

    setPendingBatchId(group.batchGroupId);
    setError(null);
    setOutcome(null);
    try {
      const reply = await client.resolveBatch({
        batch_group_id: group.batchGroupId,
        chosen_option_id: choice.option_id,
        exclude_card_ids: excluded,
      });
      const count = reply.resolved_card_ids.length;
      setOutcome(
        isDefaultOption
          ? `Approved ${count} ${count === 1 ? "card" : "cards"}.`
          : `Applied “${choice.label}” to ${count} ${count === 1 ? "card" : "cards"}.`,
      );
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setPendingBatchId(null);
    }
  }

  async function decide(card: AttentionCard, option: AttentionOption): Promise<void> {
    setPendingDecision({ cardId: card.card_id, optionId: option.option_id });
    setError(null);
    setOutcome(null);
    try {
      const reply = await client.resolveCard(card.card_id, {
        chosen_option_id: option.option_id,
      });
      // The card leaves when the Hub says it did — its `attention_card_resolved` frame, or the
      // store's healing inbox read. The outcome line only reports what the reply claimed.
      const dispatched = reply.dispatched_ticket_ids.length;
      setOutcome(
        dispatched > 0
          ? `Decided “${option.label}” — ${dispatched} ticket${dispatched === 1 ? "" : "s"} dispatched.`
          : `Decided “${option.label}”.`,
      );
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setPendingDecision(null);
    }
  }

  return (
    <section className="inbox" aria-labelledby="inbox-title">
      <h1 id="inbox-title">Attention Inbox</h1>

      {state.quickBatchesStale && (
        <p role="status" className="inbox-warning">
          The Hub could not be re-read for Quick Batch grouping, so the batches below may be out of
          date.
        </p>
      )}

      {groups.map((group) => {
        const selected = group.cards.filter((card) => !excludedCardIds.includes(card.card_id));
        const sharedOptions = sharedBatchOptions(group.cards);
        const member = group.cards[0];
        const defaultChoice = member === undefined ? null : recommendedOption(member);
        const pickedId = batchOptionById[group.batchGroupId];
        const choice =
          sharedOptions.find((option) => option.option_id === pickedId) ??
          (defaultChoice !== null &&
          sharedOptions.some((option) => option.option_id === defaultChoice.option_id)
            ? defaultChoice
            : sharedOptions[0]) ??
          null;
        const isDefaultOption =
          choice !== null &&
          defaultChoice !== null &&
          choice.option_id === defaultChoice.option_id;
        const pending = pendingBatchId === group.batchGroupId;
        const optionSelectId = `quick-batch-option-${group.batchGroupId}`;
        return (
          <section
            key={group.batchGroupId}
            className="quick-batch"
            data-testid={`quick-batch-${group.batchGroupId}`}
            aria-labelledby={`quick-batch-title-${group.batchGroupId}`}
          >
            <h2 id={`quick-batch-title-${group.batchGroupId}`}>
              Quick Batch · {group.cards.length} homogeneous Tier 1 card
              {group.cards.length === 1 ? "" : "s"}
            </h2>
            {sharedOptions.length > 0 && (
              <div className="quick-batch-option">
                <label htmlFor={optionSelectId}>Batch option</label>
                <select
                  id={optionSelectId}
                  value={choice?.option_id ?? ""}
                  disabled={pending}
                  onChange={(event) =>
                    setBatchOptionById((current) => ({
                      ...current,
                      [group.batchGroupId]: event.target.value,
                    }))
                  }
                >
                  {sharedOptions.map((option) => (
                    <option key={option.option_id} value={option.option_id}>
                      {option.label}
                    </option>
                  ))}
                </select>
              </div>
            )}
            <p className="quick-batch-note">
              One click applies <strong>{choice?.label ?? "the recommended option"}</strong> to the{" "}
              {selected.length} selected card{selected.length === 1 ? "" : "s"}; untick an exception
              to leave it for its own review.
            </p>
            <ul className="quick-batch-items">
              {group.cards.map((card) => (
                <li key={card.card_id}>
                  <label>
                    <input
                      type="checkbox"
                      checked={!excludedCardIds.includes(card.card_id)}
                      onChange={(event) => toggleMember(card.card_id, event.target.checked)}
                    />
                    <span className="quick-batch-item-title">{card.title}</span>
                  </label>
                  {card.question.trim() !== "" && (
                    <p
                      className="quick-batch-item-summary"
                      data-testid={`quick-batch-summary-${card.card_id}`}
                    >
                      {card.question}
                    </p>
                  )}
                </li>
              ))}
            </ul>
            <button
              type="button"
              disabled={pending || selected.length === 0 || choice === null}
              onClick={() => void applyBatch(group, choice, isDefaultOption)}
            >
              {pending
                ? "Approving…"
                : isDefaultOption || choice === null
                  ? `Approve Batch (${selected.length})`
                  : `Apply “${choice.label}” (${selected.length})`}
            </button>
          </section>
        );
      })}

      {error !== null && <p role="alert">{error}</p>}
      {outcome !== null && (
        <p role="status" className="inbox-outcome">
          {outcome}
        </p>
      )}

      {cards.length === 0 ? (
        <p className="inbox-empty">Nothing is waiting on you — the Attention Inbox is empty.</p>
      ) : (
        <ol className="inbox-cards" data-testid="inbox-cards">
          {cards.map((card) => (
            <CardItem
              key={card.card_id}
              card={card}
              nowMs={nowMs}
              batched={batchedCardIds.has(card.card_id)}
              pendingOptionId={
                pendingDecision !== null && pendingDecision.cardId === card.card_id
                  ? pendingDecision.optionId
                  : null
              }
              deciding={pendingDecision !== null || pendingBatchId !== null}
              onDecide={(option) => void decide(card, option)}
              {...(onInspectCard === undefined ? {} : { onInspectCard })}
            />
          ))}
        </ol>
      )}
    </section>
  );
}

/** One card of the ranked feed, with the controls that decide or inspect it. */
function CardItem({
  card,
  nowMs,
  batched,
  pendingOptionId,
  deciding,
  onDecide,
  onInspectCard,
}: {
  card: AttentionCard;
  nowMs: number;
  batched: boolean;
  /** The option this card is currently sending, so the control can show its own pending state. */
  pendingOptionId: string | null;
  /** Whether any decision is in flight, which disables every option so two cannot race. */
  deciding: boolean;
  onDecide: (option: AttentionOption) => void;
  onInspectCard?: (
    projectId: string,
    briefId: string | null,
    targetPane: InspectTargetPane,
  ) => void;
}): ReactElement {
  const recommended = recommendedOption(card);
  const hasBrief = card.brief_id.trim() !== "";
  const hasTicket = card.ticket_id != null && card.ticket_id.trim() !== "";
  const inspectable = onInspectCard !== undefined && (hasBrief || hasTicket);
  const targetPane = targetPaneForCard(card);

  return (
    <li
      className="inbox-card"
      data-testid={`card-${card.card_id}`}
      data-priority-score={card.priority_score}
    >
      <div className="inbox-card-header">
        <h3>{card.title}</h3>
        {inspectable && (
          <button
            type="button"
            className="card-inspect"
            data-testid={`inspect-card-${card.card_id}`}
            title={targetPane === "spec-studio" ? "Open in Spec Studio" : "Open in Pipeline DAG"}
            onClick={() => onInspectCard(card.project_id, hasBrief ? card.brief_id : null, targetPane)}
          >
            Inspect
          </button>
        )}
      </div>
      <p className="inbox-card-tags">
        <span className="tag-stage">{stageTag(card.kind)}</span>
        <span className="tag-tier">{card.tier === "tier_1" ? "Tier 1" : "Tier 2"}</span>
        <span className="tag-leverage">{unlockBadge(card)}</span>
        <span className="tag-wait">{formatWaitAge(card.created_at_ms, nowMs)}</span>
        {batched && <span className="tag-batch">Quick Batch</span>}
      </p>
      <p className="inbox-card-question">{card.question}</p>
      <ul className="inbox-card-options">
        {card.options.map((option) => {
          const highlighted = recommended !== null && option.option_id === recommended.option_id;
          const pending = pendingOptionId === option.option_id;
          return (
            <li
              key={option.option_id}
              className={highlighted ? "option option-recommended" : "option"}
              data-option-id={option.option_id}
              data-recommended={highlighted ? "true" : "false"}
            >
              <button
                type="button"
                className="option-decide"
                disabled={deciding}
                aria-busy={pending}
                onClick={() => onDecide(option)}
              >
                {pending ? `Deciding ${option.label}…` : option.label}
              </button>
              {highlighted && <span className="tag-recommended">Recommended</span>}
              <span className="option-description">{option.description}</span>
            </li>
          );
        })}
      </ul>
    </li>
  );
}
