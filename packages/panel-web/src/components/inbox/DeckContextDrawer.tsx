/**
 * Context Slide-Over Drawer (desktop) / Bottom Sheet (mobile `< 768px`)
 * for inspecting full AttentionCard details without cluttering the 4-element card face.
 *
 * @see docs/specs/panel-web-action-decks.md §2.1, §5
 */
import { ArrowUpRight, X } from "lucide-react";
import { useEffect } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { AttentionCard, AttentionOption } from "../../api/client";
import {
  CARD_OPTION_DISMISS_WORKTREE_CLEANUP,
  CARD_OPTION_RETRY_WORKTREE_CLEANUP,
} from "../../api/hub_rest";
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
}: DeckContextDrawerProps): ReactElement | null {
  const { t } = useTranslation();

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

  return (
    <div
      className="fixed inset-0 z-40 flex items-end justify-end md:items-stretch"
      data-testid="deck-context-drawer"
      role="dialog"
      aria-modal="false"
      aria-label={t("inbox.decks.drawerTitle")}
    >
      <div
        className="absolute inset-0 bg-black/45 backdrop-blur-[2px]"
        aria-hidden="true"
        onClick={onClose}
      />

      <aside
        className="relative z-10 flex w-full max-h-[82dvh] flex-col rounded-t-2xl border-t border-border-strong bg-panel/95 shadow-elevated backdrop-blur-xl md:max-h-none md:w-[440px] md:max-w-[92vw] md:rounded-none md:border-t-0 md:border-l"
        style={{ "--deck-accent": deckAccent } as React.CSSProperties}
      >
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
            <Badge tone={card.tier === "tier_2" ? "warning" : "info"}>
              {card.tier === "tier_2" ? "Tier 2" : "Tier 1"}
            </Badge>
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
                  const label = isRetryCleanup
                    ? t("inbox.worktreeCleanup.retry")
                    : isDismissCleanup
                      ? t("inbox.worktreeCleanup.dismiss")
                      : option.label;
                  const variant = isDismissCleanup
                    ? "secondary"
                    : isRetryCleanup
                      ? "primary"
                      : card.tier === "tier_2"
                        ? "secondary"
                        : "primary";
                  return (
                  <div
                    key={option.option_id}
                    className="flex flex-col gap-2 rounded-xl border border-border-subtle bg-elevated/60 p-3"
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
                        onClick={() => onSelectOption(card, option)}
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
        </div>
      </aside>
    </div>
  );
}
