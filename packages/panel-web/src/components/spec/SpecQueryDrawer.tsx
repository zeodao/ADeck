import { FileCode2, Loader2, MessageSquareText, Send, Sparkles, X } from "lucide-react";
import { useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient, SpecQueryResult } from "../../api/client";
import { messageOf } from "../../lib/format";
import { MarkdownContent } from "../markdown";
import { AlertBanner, Badge, Button, Card, HeadingTooltip } from "../ui";

export interface SpecQueryDrawerProps {
  open: boolean;
  onClose: () => void;
  client: PanelClient;
  briefId: string;
  activeRound: number;
  queries: SpecQueryResult[];
  readOnly?: boolean;
}

/**
 * Stateless read-only `SpecQuery` drawer (`POST /api/v1/briefs/{brief_id}/spec-query`) that
 * lets the Commander ask `pi` to explain or summarize `.scratch/<brief_id>/`, `GLOSSARY.md`, and
 * `docs/adr/` without invalidating the active Stage 2 round.
 */
export function SpecQueryDrawer({
  open,
  onClose,
  client,
  briefId,
  activeRound,
  queries,
  readOnly = false,
}: SpecQueryDrawerProps): ReactElement | null {
  const { t } = useTranslation();
  const [question, setQuestion] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [pendingQueryId, setPendingQueryId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  if (!open) return null;

  const isPendingResult =
    pendingQueryId !== null && !queries.some((entry) => entry.query_id === pendingQueryId);

  async function submitQuestion(promptText: string): Promise<void> {
    const trimmed = promptText.trim();
    if (trimmed === "") return;
    setSubmitting(true);
    setError(null);
    try {
      const reply = await client.specQuery(briefId, {
        proposal_round: activeRound,
        question: trimmed,
      });
      setPendingQueryId(reply.query_id);
      setQuestion("");
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <Card
      className="space-y-4 border-info-border bg-panel"
      data-testid="spec-query-drawer"
      aria-labelledby="spec-query-heading"
    >
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="space-y-1">
          <div className="flex items-center gap-2">
            <MessageSquareText
              className="size-4 text-info shrink-0"
              strokeWidth={1.75}
              aria-hidden="true"
            />
            <HeadingTooltip content={t("spec.stage2.specQuery.hint")}>
              <h3 id="spec-query-heading" className="text-sm font-semibold text-ink m-0">
                {t("spec.stage2.specQuery.heading")}
              </h3>
            </HeadingTooltip>
            <Badge tone="info" mono>
              {queries.length}
            </Badge>
          </div>
        </div>

        <Button
          variant="ghost"
          size="sm"
          aria-label={t("common.close")}
          onClick={onClose}
        >
          <X className="size-4" strokeWidth={1.75} aria-hidden="true" />
        </Button>
      </div>

      <form
        className={`space-y-2.5${readOnly ? " opacity-60" : ""}`}
        aria-disabled={readOnly || undefined}
        onSubmit={(event) => {
          event.preventDefault();
          if (readOnly) return;
          void submitQuestion(question);
        }}
      >
        <div className="space-y-1">
          <label
            htmlFor="spec-query-input"
            className="block text-xs font-medium text-ink-secondary"
          >
            {t("spec.stage2.specQuery.questionLabel")}
          </label>
          <textarea
            id="spec-query-input"
            rows={2}
            value={question}
            disabled={readOnly || submitting}
            placeholder={t("spec.stage2.specQuery.questionPlaceholder")}
            onChange={(event) => setQuestion(event.target.value)}
            className="w-full rounded-sm border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
          />
        </div>

        <div className="flex flex-wrap items-center justify-between gap-2">
          <Button
            type="button"
            variant="secondary"
            size="sm"
            disabled={readOnly || submitting}
            onClick={() => void submitQuestion(t("spec.stage2.specQuery.summarizePrompt"))}
          >
            <Sparkles className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>{t("spec.stage2.specQuery.summarizeButton")}</span>
          </Button>

          <Button
            type="submit"
            variant="primary"
            size="sm"
            disabled={readOnly || submitting || question.trim() === ""}
          >
            <Send className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
            <span>
              {submitting
                ? t("spec.stage2.specQuery.submitting")
                : t("spec.stage2.specQuery.askButton")}
            </span>
          </Button>
        </div>
      </form>

      {isPendingResult && (
        <div
          role="status"
          data-testid="spec-query-pending"
          className="flex items-center gap-2 rounded-sm border border-info-border bg-info-bg/50 px-3 py-2 text-xs text-ink"
        >
          <Loader2
            className="size-3.5 text-info motion-safe:animate-spin shrink-0"
            strokeWidth={1.75}
            aria-hidden="true"
          />
          <span>{t("spec.stage2.specQuery.pendingStatus")}</span>
        </div>
      )}

      {error !== null && <AlertBanner tone="danger">{error}</AlertBanner>}

      {queries.length === 0 ? (
        <p className="text-xs text-ink-muted m-0">{t("spec.stage2.specQuery.empty")}</p>
      ) : (
        <ul className="space-y-3 m-0 p-0 list-none" data-testid="spec-query-history">
          {queries.map((entry) => (
            <li
              key={entry.query_id}
              data-testid={`spec-query-item-${entry.query_id}`}
              className="rounded-md border border-border-subtle bg-subtle/60 p-3 space-y-2 text-xs"
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <strong className="text-ink font-semibold">{entry.question}</strong>
                <Badge tone="neutral" mono>
                  {entry.query_id}
                </Badge>
              </div>
              {entry.error !== undefined && entry.error !== null && entry.error !== "" && (
                <AlertBanner tone="danger" data-testid={`spec-query-error-${entry.query_id}`}>
                  {entry.error}
                </AlertBanner>
              )}
              {entry.answer !== "" && (
                <MarkdownContent compact content={entry.answer} />
              )}
              {entry.cited_files && entry.cited_files.length > 0 && (
                <div className="flex flex-wrap items-center gap-1.5 pt-1">
                  {entry.cited_files.map((filePath) => (
                    <span
                      key={filePath}
                      className="inline-flex items-center gap-1 rounded border border-border-subtle bg-canvas px-1.5 py-0.5 font-mono-tabular text-2xs text-ink-secondary"
                    >
                      <FileCode2 className="size-3 text-accent" strokeWidth={1.75} aria-hidden="true" />
                      <span>{filePath}</span>
                    </span>
                  ))}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}
