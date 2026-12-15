import { CheckCircle2, FileCode2, History } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { Stage2GrillLedger, Stage2GrillQaEntry } from "../../api/client";
import { Badge, DisclosureCard, EmptyState } from "../ui";

export interface GrillLedgerPanelProps {
  ledger: Stage2GrillLedger | null | undefined;
  defaultOpen?: boolean;
}

/**
 * Collapsible ledger of `<REPO_ROOT>/...` files exposed across `/grill-with-docs` rounds
 * together with prior Q&A decisions grouped by `grill_round` and Commander notes.
 */
export function GrillLedgerPanel({
  ledger,
  defaultOpen = false,
}: GrillLedgerPanelProps): ReactElement | null {
  const { t } = useTranslation();

  if (ledger === null || ledger === undefined) return null;
  const exposedFiles = ledger.exposed_files ?? [];
  const qaHistory = ledger.qa_history ?? [];
  const notes = ledger.commander_notes ?? [];
  const isEmpty = exposedFiles.length === 0 && qaHistory.length === 0 && notes.length === 0;

  // Group Q&A entries by `grill_round`, latest round first.
  const groupsMap = new Map<number, { entry: Stage2GrillQaEntry; index: number }[]>();
  qaHistory.forEach((entry, index) => {
    const list = groupsMap.get(entry.grill_round) ?? [];
    list.push({ entry, index });
    groupsMap.set(entry.grill_round, list);
  });
  const sortedRounds = Array.from(groupsMap.keys()).sort((a, b) => b - a);

  return (
    <DisclosureCard
      defaultOpen={defaultOpen}
      testId="grill-ledger-disclosure"
      title={
        <span className="inline-flex items-center gap-2">
          <History className="size-4 text-info shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("spec.stage2.grill.ledgerHeading")}</span>
        </span>
      }
      meta={
        <>
          <Badge tone="info" mono>
            {t("spec.stage2.grill.filesCount", { count: exposedFiles.length })}
          </Badge>
          {qaHistory.length > 0 && (
            <Badge tone="neutral" mono>
              {t("spec.stage2.grill.qaCount", { count: qaHistory.length })}
            </Badge>
          )}
        </>
      }
    >
      {isEmpty ? (
        <EmptyState
          icon={<History className="size-5" strokeWidth={1.75} aria-hidden="true" />}
          title={t("spec.stage2.grill.emptyLedgerTitle")}
          description={t("spec.stage2.grill.emptyLedgerBody")}
          data-testid="grill-ledger-empty"
        />
      ) : (
        <div className="space-y-4">
          {exposedFiles.length > 0 && (
            <div className="space-y-1.5">
              <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                {t("spec.stage2.grill.exposedFilesTitle")}
              </h4>
              <ul className="grid grid-cols-1 gap-1.5 sm:grid-cols-2 m-0 p-0 list-none">
                {exposedFiles.map((filePath) => (
                  <li
                    key={filePath}
                    className="flex items-center gap-1.5 rounded-lg border border-border-subtle bg-subtle/60 px-2.5 py-1.5"
                  >
                    <FileCode2
                      className="size-3.5 shrink-0 text-accent"
                      strokeWidth={1.75}
                      aria-hidden="true"
                    />
                    <code className="font-mono-tabular break-all text-xs text-ink">{filePath}</code>
                  </li>
                ))}
              </ul>
            </div>
          )}

          {sortedRounds.length > 0 && (
            <div className="space-y-2">
              <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                {t("spec.stage2.grill.qaHistoryTitle")}
              </h4>
              <div className="space-y-2">
                {sortedRounds.map((gRound, groupIdx) => {
                  const items = groupsMap.get(gRound) ?? [];
                  return (
                    <DisclosureCard
                      key={`grill-group-${gRound}`}
                      defaultOpen={groupIdx === 0}
                      testId={`grill-round-group-${gRound}`}
                      title={t("spec.stage2.grill.roundGroupTitle", { round: gRound })}
                      meta={
                        <Badge tone="neutral" mono>
                          {items.length}
                        </Badge>
                      }
                    >
                      <ul className="space-y-2 m-0 p-0 list-none">
                        {items.map(({ entry, index }) => {
                          const options = entry.options ?? [];
                          const answer = entry.answer?.trim() ?? "";
                          const isCustom =
                            answer !== "" && options.length > 0 && !options.includes(answer);

                          return (
                            <li
                              key={`${entry.grill_round}-${entry.question_id}-${index}`}
                              className="rounded-lg border border-border-subtle bg-subtle/60 p-2.5 space-y-2 text-xs"
                            >
                              <div className="flex flex-wrap items-center justify-between gap-2">
                                <span className="font-semibold text-ink">{entry.question}</span>
                                <Badge tone="neutral" mono>
                                  {`G${entry.grill_round} · ${entry.question_id}`}
                                </Badge>
                              </div>

                              {options.length > 0 && (
                                <ul className="flex flex-wrap gap-1.5 m-0 p-0 list-none">
                                  {options.map((opt) => {
                                    const selected = answer === opt;
                                    return (
                                      <li key={opt}>
                                        <span
                                          data-selected={selected ? "true" : "false"}
                                          className={`inline-flex items-center gap-1 rounded-md border px-2 py-0.5 text-xs ${
                                            selected
                                              ? "border-accent-border bg-accent-soft text-ink font-medium"
                                              : "border-border-subtle bg-canvas text-ink-muted"
                                          }`}
                                        >
                                          {selected && (
                                            <CheckCircle2
                                              className="size-3 text-accent shrink-0"
                                              strokeWidth={2}
                                              aria-hidden="true"
                                            />
                                          )}
                                          <span>{opt}</span>
                                        </span>
                                      </li>
                                    );
                                  })}
                                </ul>
                              )}

                              <div className="flex flex-wrap items-center gap-1.5 text-ink-secondary">
                                {answer !== "" ? (
                                  <>
                                    <span>{answer}</span>
                                    {isCustom && (
                                      <Badge tone="accent" data-testid="grill-custom-badge">
                                        {t("spec.stage2.grill.customBadge")}
                                      </Badge>
                                    )}
                                  </>
                                ) : (
                                  <span className="italic text-ink-muted">
                                    {t("spec.stage2.grill.unansweredTag")}
                                  </span>
                                )}
                              </div>
                            </li>
                          );
                        })}
                      </ul>
                    </DisclosureCard>
                  );
                })}
              </div>
            </div>
          )}

          {notes.length > 0 && (
            <div className="space-y-1.5">
              <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
                {t("spec.stage2.grill.notesTitle")}
              </h4>
              <ul className="space-y-1 pl-4 m-0 text-xs text-ink-secondary">
                {notes.map((note, idx) => (
                  <li key={`${idx}-${note.slice(0, 24)}`}>{note}</li>
                ))}
              </ul>
            </div>
          )}
        </div>
      )}
    </DisclosureCard>
  );
}
