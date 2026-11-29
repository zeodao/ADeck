/**
 * The Attention Inbox: the console's landing view.
 *
 * `docs/specs/m5-panel-web.md` §Solution §2 and ticket M5-T2 spell the contract out, and this file
 * is where each clause is *decided*:
 *
 * * **Order is the Hub's, not the view's.** `selectOpenCards` (`api/sse_store.ts`) is the console's
 *   one ranking rule — descending `priority_score`, then the longest wait, then the card id — and it
 *   mirrors `attention_ranker::AttentionRanker::rank`. Re-sorting here would be a second opinion
 *   about ROI, so the view only filters the projection down to `Open` cards (a card reaches this
 *   state map only while the Hub calls it open, but a stale snapshot can hold anything).
 * * **Quick Batch membership is the Hub's answer too.** `GET /api/v1/attention-inbox` returns the
 *   groups, because eligibility is a router fact (`web_api::is_batchable`) rather than something the
 *   browser may re-derive from `tier` and `batch_group_id`; the view joins each group to the open
 *   cards it names and renders nothing for a group whose members have all left.
 * * **The leverage badge is the card's own count.** `priority.downstream_blocked_count` is the
 *   `N_downstream` term of the score ([ADR 0005](../../../../docs/adr/0005-attention-score-is-an-additive-weighted-sum.md)),
 *   so the badge the Commander reads is the same number that ranked the card.
 * * **The wait age is computed, not stored.** ADR 0005 makes wait age `now - created_at_ms` and
 *   explicitly not a column, so the view derives it from the card and an injected clock; the
 *   `priority.wait_age_ms` snapshot is the Hub's value at ranking time and is not re-used here.
 * * **The recommended option is derived, because the card does not carry one.** M1's `AttentionCard`
 *   has no `recommended_option` field; the two places a recommendation exists are the Hub's option
 *   order (every builder writes its affirmative option first — `approve_and_freeze`, `tier2_approve`,
 *   `accept_and_merge`) and the Stage 3 ask text, where `web_api::stage3_question_card` folds
 *   `HumanDecisionRequestedEvent::recommended_option` into `question` as ``agent recommends `X` ``.
 *   [`recommendedOption`] reads the named recommendation first and falls back to the first option, so
 *   an agent's own recommendation is never overridden by a convention. The highlight is a hint, not a
 *   default: it never decides anything on its own.
 * * **Every card is decidable, batched or not.** A Quick Batch only ever carries a homogeneous
 *   `Tier 1` group of two or more (`attention_ranker::quick_batches`), so a `tier2_approval_gate` is
 *   never a member and one `stage3_blocked_question` without a twin gets no batch either. Every card
 *   therefore renders one button per option, and each calls `client.resolveCard` with that
 *   `chosen_option_id` — the same route the Spec Studio and the board use. The Hub owns what happens
 *   next (build a DAG, land a branch, reply to a waiting ask and resume the blocked ticket); the view
 *   only reports the pending state and the answer, and the card leaves on the Hub's own
 *   `attention_card_resolved` frame. A card whose options need answers the inbox cannot collect (a
 *   Stage 2 gate with mandatory `open_questions`) is refused by the Hub and that refusal is what the
 *   Commander reads, because inventing an answer here would be deciding for them.
 * * **A Quick Batch decision sends exclusions, because that is the wire contract.**
 *   `POST /api/v1/attention-inbox/batch-resolve` takes `batch_group_id` plus `exclude_card_ids`, and
 *   the Hub resolves `batch.card_ids` minus that list (`web_api::resolve_batch`). The deselected ids
 *   are therefore what travels, and every other member is resolved — sending the selected ids instead
 *   would be a field the Hub does not have. The view never removes the cards itself on the reply:
 *   the resolved card leaves when the Hub says so, on its `attention_card_resolved` frames, and until
 *   then the outcome line reports what the reply claimed.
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
import type { PanelState } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { formatWaitAge, messageOf } from "../lib/format";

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

/** The open cards, in the Hub's ranking order. */
function openCards(state: PanelState): AttentionCard[] {
  return selectOpenCards(state).filter((card) => card.status === "open");
}

/**
 * The Hub's Quick Batches, joined to the open cards each one names.
 *
 * A group whose members have all been resolved — or that names cards this snapshot never received —
 * is dropped rather than rendered empty, and no group the Hub did not send is invented.
 */
export function quickBatchGroups(state: PanelState): QuickBatchGroup[] {
  const byCardId = new Map(openCards(state).map((card) => [card.card_id, card]));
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
}: AttentionInboxProps): ReactElement {
  const [excludedCardIds, setExcludedCardIds] = useState<readonly string[]>([]);
  const [pendingBatchId, setPendingBatchId] = useState<string | null>(null);
  const [pendingDecision, setPendingDecision] = useState<{
    cardId: string;
    optionId: string;
  } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<string | null>(null);

  const nowMs = now();
  const cards = openCards(state);
  const groups = quickBatchGroups(state);
  const batchedCardIds = new Set(groups.flatMap((group) => group.cards.map((card) => card.card_id)));

  function toggleMember(cardId: string, included: boolean): void {
    setExcludedCardIds((current) => {
      if (included) return current.filter((id) => id !== cardId);
      return current.includes(cardId) ? current : [...current, cardId];
    });
  }

  async function approve(group: QuickBatchGroup): Promise<void> {
    const member = group.cards[0];
    const choice = member === undefined ? null : recommendedOption(member);
    // A group is homogeneous by construction (`sha256(project + kind + ordered option ids)`), so the
    // first member's option is the option every member has. Nothing is sent without one: the Hub
    // requires a `chosen_option_id` (`web_api::resolution_for`).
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
      setOutcome(`Approved ${count} ${count === 1 ? "card" : "cards"}.`);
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
        const member = group.cards[0];
        const choice = member === undefined ? null : recommendedOption(member);
        const pending = pendingBatchId === group.batchGroupId;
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
                    <span>{card.title}</span>
                  </label>
                </li>
              ))}
            </ul>
            <button
              type="button"
              disabled={pending || selected.length === 0}
              onClick={() => void approve(group)}
            >
              {pending ? "Approving…" : `Approve Batch (${selected.length})`}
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
            />
          ))}
        </ol>
      )}
    </section>
  );
}

/** One card of the ranked feed, with the controls that decide it. */
function CardItem({
  card,
  nowMs,
  batched,
  pendingOptionId,
  deciding,
  onDecide,
}: {
  card: AttentionCard;
  nowMs: number;
  batched: boolean;
  /** The option this card is currently sending, so the control can show its own pending state. */
  pendingOptionId: string | null;
  /** Whether any decision is in flight, which disables every option so two cannot race. */
  deciding: boolean;
  onDecide: (option: AttentionOption) => void;
}): ReactElement {
  const recommended = recommendedOption(card);
  return (
    <li
      className="inbox-card"
      data-testid={`card-${card.card_id}`}
      data-priority-score={card.priority_score}
    >
      <h3>{card.title}</h3>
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
