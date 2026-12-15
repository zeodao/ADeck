import { BookOpen, FileText } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { DomainDocDraft } from "../../api/client";
import { Badge, DisclosureCard, ExpandableText } from "../ui";

export interface DomainDocDraftPanelProps {
  draft: DomainDocDraft | null | undefined;
  defaultOpen?: boolean;
}

/**
 * Preview of Stage 2 `/grill-with-docs` domain documentation updates (`GLOSSARY.md` entries and
 * `docs/adr/` records) from the active round.
 */
export function DomainDocDraftPanel({
  draft,
  defaultOpen = true,
}: DomainDocDraftPanelProps): ReactElement | null {
  const { t } = useTranslation();

  if (draft === null || draft === undefined) return null;
  const glossaryUpdates = draft.glossary_updates ?? [];
  const adrDrafts = draft.adr_drafts ?? [];

  if (glossaryUpdates.length === 0 && adrDrafts.length === 0) {
    return null;
  }

  return (
    <DisclosureCard
      defaultOpen={defaultOpen}
      testId="domain-doc-draft-disclosure"
      title={
        <span className="inline-flex items-center gap-2">
          <BookOpen className="size-4 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("spec.stage2.domainDocs.heading")}</span>
        </span>
      }
      meta={
        <>
          {glossaryUpdates.length > 0 && (
            <Badge tone="info" mono>
              {t("spec.stage2.domainDocs.glossaryCount", { count: glossaryUpdates.length })}
            </Badge>
          )}
          {adrDrafts.length > 0 && (
            <Badge tone="accent" mono>
              {t("spec.stage2.domainDocs.adrCount", { count: adrDrafts.length })}
            </Badge>
          )}
        </>
      }
    >
      <div className="space-y-4">
        {glossaryUpdates.length > 0 && (
          <div className="space-y-2">
            <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
              {t("spec.stage2.domainDocs.glossaryHeading")}
            </h4>
            <ul className="space-y-2 m-0 p-0 list-none" data-testid="domain-doc-glossary-list">
              {glossaryUpdates.map((entry, idx) => (
                <li
                  key={`${entry.term}-${idx}`}
                  className="rounded-sm border border-border-subtle bg-subtle/60 p-2.5 space-y-1 text-xs"
                >
                  <div className="flex flex-wrap items-center gap-2">
                    <strong className="font-semibold text-ink">{entry.term}</strong>
                    {entry.section != null && entry.section.trim() !== "" && (
                      <Badge tone="neutral">{entry.section}</Badge>
                    )}
                  </div>
                  <p className="text-ink-secondary m-0 leading-relaxed">{entry.definition}</p>
                </li>
              ))}
            </ul>
          </div>
        )}

        {adrDrafts.length > 0 && (
          <div className="space-y-2">
            <h4 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
              {t("spec.stage2.domainDocs.adrHeading")}
            </h4>
            <ul className="space-y-2.5 m-0 p-0 list-none" data-testid="domain-doc-adr-list">
              {adrDrafts.map((adr, idx) => (
                <li
                  key={`${adr.filename}-${idx}`}
                  className="rounded-sm border border-border-subtle bg-subtle/60 p-3 space-y-2 text-xs"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="inline-flex items-center gap-1.5 font-semibold text-ink">
                      <FileText
                        className="size-3.5 text-accent shrink-0"
                        strokeWidth={1.75}
                        aria-hidden="true"
                      />
                      <span>{adr.title}</span>
                    </span>
                    <div className="flex items-center gap-1.5">
                      <code className="font-mono-tabular rounded border border-border-subtle bg-canvas px-1.5 py-0.5 text-2xs text-ink-secondary">
                        {adr.filename}
                      </code>
                      {adr.status != null && adr.status.trim() !== "" && (
                        <Badge tone="info">{adr.status}</Badge>
                      )}
                    </div>
                  </div>
                  <div className="space-y-1.5 text-ink-secondary">
                    <div className="space-y-0.5">
                      <strong className="text-ink">
                        {t("spec.stage2.domainDocs.adrContext")}:
                      </strong>
                      <ExpandableText
                        text={adr.context}
                        className="text-xs text-ink-secondary leading-relaxed whitespace-pre-wrap m-0"
                      />
                    </div>
                    <div className="space-y-0.5">
                      <strong className="text-ink">
                        {t("spec.stage2.domainDocs.adrDecision")}:
                      </strong>
                      <ExpandableText
                        text={adr.decision}
                        className="text-xs text-ink-secondary leading-relaxed whitespace-pre-wrap m-0"
                      />
                    </div>
                    {adr.consequences && adr.consequences.length > 0 && (
                      <div>
                        <strong className="text-ink">
                          {t("spec.stage2.domainDocs.adrConsequences")}:
                        </strong>
                        <ul className="mt-1 pl-4 m-0 space-y-0.5">
                          {adr.consequences.map((item, cIdx) => (
                            <li key={`${cIdx}-${item.slice(0, 20)}`}>{item}</li>
                          ))}
                        </ul>
                      </div>
                    )}
                  </div>
                </li>
              ))}
            </ul>
          </div>
        )}
      </div>
    </DisclosureCard>
  );
}
