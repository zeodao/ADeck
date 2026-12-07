import { FileCode2, History } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { Stage2GrillLedger } from "../../api/client";
import { Badge, DisclosureCard } from "../ui";

export interface GrillLedgerPanelProps {
  ledger: Stage2GrillLedger | null | undefined;
  defaultOpen?: boolean;
}

/**
 * Collapsible ledger of `<REPO_ROOT>/...` files exposed across `/grill-with-docs` rounds
 * together with prior Q&A decisions and Commander notes.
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

  if (exposedFiles.length === 0 && qaHistory.length === 0 && notes.length === 0) {
    return null;
  }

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
                  className="flex items-center gap-1.5 rounded-[8px] border border-border-subtle bg-subtle/60 px-2.5 py-1.5"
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

        {qaHistory.length > 0 && (
          <div className="space-y-1.5">
            <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
              {t("spec.stage2.grill.qaHistoryTitle")}
            </h4>
            <ul className="space-y-2 m-0 p-0 list-none">
              {qaHistory.map((entry, idx) => (
                <li
                  key={`${entry.grill_round}-${entry.question_id}-${idx}`}
                  className="rounded-[8px] border border-border-subtle bg-subtle/60 p-2.5 space-y-1 text-xs"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="font-semibold text-ink">{entry.question}</span>
                    <Badge tone="neutral" mono>
                      {`G${entry.grill_round} · ${entry.question_id}`}
                    </Badge>
                  </div>
                  <div className="text-ink-secondary">
                    {entry.answer ?? (
                      <span className="italic text-ink-muted">
                        {t("spec.stage2.grill.unansweredTag")}
                      </span>
                    )}
                  </div>
                </li>
              ))}
            </ul>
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
    </DisclosureCard>
  );
}
