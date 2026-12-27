/**
 * Context Slide-Over Drawer (desktop) / Bottom Sheet (mobile `< 768px`)
 * for inspecting full AttentionCard details, choosing preset options, or
 * submitting a mutually exclusive `custom_decision` answer on question cards.
 *
 * @see docs/specs/panel-web-action-decks.md
 */
import { ArrowUpRight, Send, X } from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, AttentionOption } from "../../api/client";
import {
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
} from "../../api/hub_rest";
import { requiresDestructiveConfirmation, supportsCustomDecision } from "../../lib/deck_buckets";
import { MarkdownContent } from "../markdown";
import { Badge, Button } from "../ui";

export interface DeckContextDrawerProps {
  card: AttentionCard | null;
  projectName?: string | undefined;
  isBriefArchived?: boolean;
  deckAccent: string;
  waitAge: string;
  onClose: () => void;
  onInspect: (card: AttentionCard) => void;
  onSelectOption: (card: AttentionCard, option: AttentionOption) => void;
  onSubmitCustomDecision?: (card: AttentionCard, note: string) => void;
}

export function DeckContextDrawer({
  card,
  projectName,
  isBriefArchived = false,
  deckAccent,
  waitAge,
  onClose,
  onInspect,
  onSelectOption,
  onSubmitCustomDecision,
}: DeckContextDrawerProps): ReactElement | null {
  const { t } = useTranslation();
  const [customDraft, setCustomDraft] = useState("");

  useEffect(() => {
    setCustomDraft("");
  }, [card?.card_id]);

  useEffect(() => {
    if (card === null) return;
    const onKeyDown = (event: KeyboardEvent): void => {
      if (event.key === "Escape") {
        event.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [card, onClose]);

  if (card === null) return null;

  const allowCustom = supportsCustomDecision(card);
  const trimmedCustom = customDraft.trim();

  const submitCustom = (): void => {
    if (!allowCustom || trimmedCustom === "" || onSubmitCustomDecision === undefined) return;
    onSubmitCustomDecision(card, trimmedCustom);
    setCustomDraft("");
    onClose();
  };

  return (
    <div
      className="fixed inset-0 z-40 flex items-end justify-end md:items-stretch"
      data-testid="deck-context-drawer"
      role="dialog"
      aria-modal="false"
      aria-label={t("inbox.decks.drawerTitle")}
    >
      <div
        className="absolute inset-0 bg-black/55 backdrop-blur-[3px]"
        aria-hidden="true"
        onClick={onClose}
      />

      <aside
        className="relative z-10 flex w-full max-h-[82dvh] flex-col rounded-t-2xl border-t border-border-strong bg-panel/96 shadow-elevated backdrop-blur-xl md:max-h-none md:w-[440px] md:max-w-[92vw] md:rounded-none md:border-t-0 md:border-l"
        style={{ "--deck-accent": deckAccent } as React.CSSProperties}
      >
        <div
          aria-hidden="true"
          className="pointer-events-none absolute inset-x-0 top-0 h-0.5"
          style={{
            background: `linear-gradient(90deg, ${deckAccent}, color-mix(in oklab, ${deckAccent} 20%, transparent))`,
          }}
        />
        <div className="flex items-center justify-between gap-2 border-b border-border-subtle px-4 py-3">
          <div className="flex min-w-0 items-center gap-2">
            <span
              className="size-2.5 shrink-0 rounded-full"
              style={{ backgroundColor: deckAccent }}
              aria-hidden="true"
            />
            <h3 className="truncate text-sm font-semibold text-ink m-0">
              {t("inbox.decks.drawerTitle")}
            </h3>
            {projectName && <Badge tone="neutral">{projectName}</Badge>}
            <span className="shrink-0 font-mono-tabular text-xs text-ink-muted">{waitAge}</span>
          </div>

          <div className="flex items-center gap-1">
            {card.brief_id && (
              <button
                type="button"
                onClick={() => onInspect(card)}
                title={t("inbox.decks.inspect")}
                aria-label={t("inbox.decks.inspect")}
                className="inline-flex size-8 items-center justify-center rounded-lg text-ink-secondary hover:bg-elevated hover:text-ink cursor-pointer"
              >
                <ArrowUpRight className="size-4" strokeWidth={1.75} aria-hidden="true" />
              </button>
            )}
            <button
              type="button"
              data-testid="drawer-close-btn"
              onClick={onClose}
              aria-label={t("common.close")}
              className="inline-flex size-8 items-center justify-center rounded-lg text-ink-secondary hover:bg-elevated hover:text-ink cursor-pointer"
            >
              <X className="size-4" strokeWidth={1.75} aria-hidden="true" />
            </button>
          </div>
        </div>

        <div className="flex-1 overflow-y-auto px-4 py-4 space-y-4">
          <div className="flex flex-wrap items-center gap-2">
            <code className="rounded bg-elevated px-2 py-0.5 font-mono-tabular text-xs text-ink-secondary">
              {card.kind}
            </code>
            {card.brief_id && (
              <code className="rounded border border-border-subtle bg-well px-2 py-0.5 font-mono-tabular text-xs text-ink-secondary">
                {card.brief_id}
              </code>
            )}
            {isBriefArchived && card.brief_id && (
              <Badge tone="neutral">{t("inbox.worktreeCleanup.archivedBriefBadge")}</Badge>
            )}
            {card.priority.downstream_blocked_count > 0 && (
              <Badge tone="neutral">
                {`Unlocks ${card.priority.downstream_blocked_count}`}
              </Badge>
            )}
          </div>

          <div className="rounded-xl border border-border-subtle bg-well/60 p-3 text-sm text-ink">
            <MarkdownContent content={card.question} />
          </div>

          {card.options.length > 0 && (
            <div className="space-y-2">
              <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                {t("inbox.decks.drawerOptions")}
              </h4>
              <div className="space-y-2">
                {card.options.map((option) => {
                  const isRetryCleanup = option.option_id === CARD_OPTION_RETRY_WORKTREE_CLEANUP;
                  const isDismissCleanup = option.option_id === CARD_OPTION_DISMISS_WORKTREE_CLEANUP;
                  const isDestructive = requiresDestructiveConfirmation(option.option_id);
                  const label = isRetryCleanup
                    ? t("inbox.worktreeCleanup.retry")
                    : isDismissCleanup
                      ? t("inbox.worktreeCleanup.dismiss")
                      : option.label;
                  const variant = isDismissCleanup
                    ? "secondary"
                    : isDestructive
                      ? "primary"
                      : isRetryCleanup
                        ? "primary"
                        : "secondary";
                  return (
                    <div
                      key={option.option_id}
                      className="flex flex-col gap-2 rounded-xl border border-border-subtle bg-elevated/60 p-3 transition-colors hover:border-border-strong hover:bg-elevated/85"
                    >
                      <div className="flex items-start justify-between gap-2">
                        <div className="min-w-0 space-y-0.5">
                          <div className="text-sm font-medium text-ink">{label}</div>
                          {option.description && (
                            <p className="text-xs text-ink-secondary m-0">{option.description}</p>
                          )}
                        </div>
                        <Button
                          size="sm"
                          variant={variant}
                          data-testid={`drawer-option-${option.option_id}`}
                          onClick={() => {
                            // Never attach custom draft text when choosing a preset option.
                            onSelectOption(card, option);
                            onClose();
                          }}
                        >
                          {label}
                        </Button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          )}

          {allowCustom && (
            <div
              className="space-y-2 border-t border-border-subtle pt-4"
              data-testid="drawer-custom-decision-section"
            >
              <div className="flex items-center justify-between gap-2">
                <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                  {t("inbox.decks.customDecisionTitle")}
                </h4>
                <span className="text-[11px] text-ink-muted">
                  {t("inbox.decks.customDecisionHint")}
                </span>
              </div>
              <textarea
                data-testid="drawer-custom-decision-input"
                rows={3}
                value={customDraft}
                onChange={(event) => setCustomDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (
                    event.key === "Enter" &&
                    (event.metaKey || event.ctrlKey) &&
                    !event.nativeEvent.isComposing
                  ) {
                    event.preventDefault();
                    submitCustom();
                  }
                }}
                placeholder={t("inbox.decks.customDecisionPlaceholder")}
                className="w-full resize-y rounded-xl border border-border-subtle bg-well/80 p-3 text-xs leading-relaxed text-ink placeholder:text-ink-muted focus:border-[var(--deck-accent)] focus:outline-none"
              />
              <div className="flex justify-end">
                <Button
                  size="sm"
                  variant="primary"
                  data-testid="drawer-custom-decision-submit"
                  disabled={trimmedCustom === ""}
                  onClick={submitCustom}
                >
                  <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                  <span>{t("inbox.decks.customDecisionSubmit")}</span>
                </Button>
              </div>
            </div>
          )}
        </div>
      </aside>
    </div>
  );
}
