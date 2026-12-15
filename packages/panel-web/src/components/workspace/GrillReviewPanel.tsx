import { CheckCircle2, Loader2, Send, ShieldAlert } from "lucide-react";
import { useEffect, useId, useState } from "react";
import type { KeyboardEvent, ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, PanelClient, Stage2SubState } from "../../api/client";
import {
  CARD_OPTION_REPLY_GRILL,
  CARD_OPTION_WRAP_UP_GRILL,
  type BriefSummary,
  type RoundResponse,
  type Stage2ChatTurn,
} from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import { AlertBanner, Badge, Button, Card } from "../ui";
import type { StageTwoTransition } from "./ReportPanel";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface GrillReviewPanelProps {
  client: PanelClient;
  brief: BriefSummary;
  round: RoundResponse | null;
  activeRound: number;
  substate: Stage2SubState;
  card: AttentionCard | null;
  onDecided: (transition: StageTwoTransition) => void;
  readOnly?: boolean;
}

/** Persistent single-session conversational `/grill-with-docs` panel (`ADR-0020`). */
export function GrillReviewPanel({
  client,
  round,
  activeRound,
  substate,
  card,
  onDecided,
  readOnly = false,
}: GrillReviewPanelProps): ReactElement {
  const { t } = useTranslation();
  const replyInputId = useId();
  const turns: Stage2ChatTurn[] = round?.chat_turns ?? [];
  const [replyText, setReplyText] = useState("");
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setReplyText("");
  }, [activeRound, turns.length]);

  const trimmedReply = replyText.trim();
  const isWaitingAnswer = substate === "wait_grill_answer";
  const isRunning = substate === "worker_exploring" || substate === "wrapping_up";
  const canInteract = !readOnly && isWaitingAnswer && card !== null;

  async function submitReply(): Promise<void> {
    if (!canInteract || card === null || trimmedReply === "") return;
    setBusy(CARD_OPTION_REPLY_GRILL);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: CARD_OPTION_REPLY_GRILL,
        note: trimmedReply,
      });
      setReplyText("");
      onDecided({ round: activeRound, substate: "worker_exploring" });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  async function submitWrapUp(): Promise<void> {
    if (!canInteract || card === null) return;
    setBusy(CARD_OPTION_WRAP_UP_GRILL);
    setError(null);
    try {
      await client.resolveCard(card.card_id, {
        chosen_option_id: CARD_OPTION_WRAP_UP_GRILL,
        ...(trimmedReply === "" ? {} : { note: trimmedReply }),
      });
      setReplyText("");
      onDecided({ round: activeRound, substate: "wrapping_up" });
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(null);
    }
  }

  function onReplyKeyDown(event: KeyboardEvent<HTMLTextAreaElement>): void {
    // IME-safe shortcut check (Ctrl/Cmd + Enter).
    if ((event.ctrlKey || event.metaKey) && event.key === "Enter") {
      event.preventDefault();
      if (event.nativeEvent.isComposing || event.keyCode === 229) {
        return;
      }
      if (trimmedReply !== "" && busy === null) {
        void submitReply();
      }
    }
  }

  return (
    <div className="space-y-4" data-testid="grill-review-panel">
      <Card className="space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-base font-semibold text-ink m-0">
            {t("spec.stage2.conversationalGrill.title", { round: activeRound })}
          </h3>
          {isRunning && (
            <span className="inline-flex items-center gap-1.5 text-xs font-medium text-info">
              <Loader2 className="size-3.5 motion-safe:animate-spin" aria-hidden="true" />
              <span>
                {substate === "wrapping_up"
                  ? t("spec.stage2.conversationalGrill.wrappingUpBanner")
                  : t("spec.stage2.conversationalGrill.runningBanner")}
              </span>
            </span>
          )}
        </div>

        {turns.length === 0 ? (
          <p className="text-sm text-ink-muted m-0" data-testid="grill-empty-history">
            {t("spec.stage2.conversationalGrill.emptyHistory")}
          </p>
        ) : (
          <ol
            className="m-0 p-0 list-none space-y-3"
            data-testid="grill-chat-turns"
            aria-label={t("spec.stage2.conversationalGrill.title", { round: activeRound })}
          >
            {turns.map((turn) => {
              const isAssistant = turn.role === "assistant";
              const isCommander = turn.role === "commander";
              const roleLabel = isAssistant
                ? t("spec.stage2.conversationalGrill.roleAssistant")
                : isCommander
                  ? t("spec.stage2.conversationalGrill.roleCommander")
                  : t("spec.stage2.conversationalGrill.roleSystem");
              const rolledBack = turn.rolled_back_paths ?? [];
              return (
                <li
                  key={`${turn.turn_index}-${turn.role}`}
                  data-testid={`grill-turn-${turn.turn_index}`}
                  className={`rounded-lg border p-3 space-y-2 ${
                    isCommander
                      ? "border-accent/40 bg-accent/5"
                      : isAssistant
                        ? "border-border-subtle bg-elevated/60"
                        : "border-border-subtle bg-subtle/50"
                  }`}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2">
                      <Badge tone={isCommander ? "accent" : isAssistant ? "info" : "neutral"}>
                        {roleLabel}
                      </Badge>
                      <span className="text-xs font-mono text-ink-muted">#{turn.turn_index}</span>
                    </div>
                    {rolledBack.length > 0 && (
                      <Badge
                        tone="warning"
                        data-testid={`grill-turn-rollback-${turn.turn_index}`}
                        title={rolledBack.join(", ")}
                      >
                        <ShieldAlert className="size-3 mr-1" aria-hidden="true" />
                        {t("spec.stage2.conversationalGrill.rolledBackBadge", {
                          count: rolledBack.length,
                        })}
                      </Badge>
                    )}
                  </div>
                  <div className="text-sm text-ink leading-relaxed whitespace-pre-wrap break-words">
                    {turn.content}
                  </div>
                </li>
              );
            })}
          </ol>
        )}
      </Card>

      {canInteract && (
        <Card className="space-y-3" data-testid="grill-composer">
          {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}

          <div className="space-y-1.5">
            <label htmlFor={replyInputId} className="block text-sm font-medium text-ink">
              {t("spec.stage2.conversationalGrill.replyLabel")}
            </label>
            <textarea
              id={replyInputId}
              rows={3}
              value={replyText}
              disabled={busy !== null}
              onChange={(event) => setReplyText(event.target.value)}
              onKeyDown={onReplyKeyDown}
              placeholder={t("spec.stage2.conversationalGrill.replyPlaceholder")}
              data-testid="grill-reply-input"
              className={INPUT_CLASS}
            />
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="primary"
              disabled={busy !== null || trimmedReply === ""}
              aria-busy={busy === CARD_OPTION_REPLY_GRILL}
              data-testid="grill-send-reply-btn"
              onClick={() => void submitReply()}
            >
              <Send className="size-3.5" aria-hidden="true" />
              <span>
                {busy === CARD_OPTION_REPLY_GRILL
                  ? t("spec.stage2.conversationalGrill.sendingReply")
                  : t("spec.stage2.conversationalGrill.sendReply")}
              </span>
            </Button>

            <Button
              type="button"
              variant="secondary"
              disabled={busy !== null}
              aria-busy={busy === CARD_OPTION_WRAP_UP_GRILL}
              data-testid="grill-wrap-up-btn"
              onClick={() => void submitWrapUp()}
            >
              <CheckCircle2 className="size-3.5" aria-hidden="true" />
              <span>
                {busy === CARD_OPTION_WRAP_UP_GRILL
                  ? t("spec.stage2.conversationalGrill.wrappingUpButton")
                  : t("spec.stage2.conversationalGrill.wrapUp")}
              </span>
            </Button>
          </div>
        </Card>
      )}
    </div>
  );
}
