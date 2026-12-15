import {
  CheckCircle2,
  FileCode2,
  Layers,
  ShieldCheck,
  Sparkles,
  XCircle,
} from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { ComparisonReport, ProposalBody } from "../../api/client";
import { Badge, Card, DisclosureCard } from "../ui";

/** Structured rendering of a `ProposalBody` (synthesized, Worker, or MCP). */
export function ProposalView({ body }: { body: ProposalBody }): ReactElement {
  const { t } = useTranslation();

  return (
    <div className="space-y-4 text-sm">
      <div className="space-y-2.5">
        <div className="rounded-sm border border-border-subtle bg-subtle/70 p-3 space-y-1">
          <div className="text-xs font-semibold uppercase tracking-wider text-ink-muted">
            {t("spec.stage2.understandingLabel")}
          </div>
          <p className="text-ink leading-relaxed m-0">{body.understanding}</p>
        </div>

        <div className="grid grid-cols-1 gap-2.5 md:grid-cols-2">
          <div className="rounded-sm border border-border-subtle bg-subtle/70 p-3 space-y-1">
            <div className="text-xs font-semibold uppercase tracking-wider text-ink-muted">
              {t("spec.stage2.interfaceLabel")}
            </div>
            <p className="text-ink-secondary leading-relaxed m-0">
              {body.interface_and_data_flow}
            </p>
          </div>
          <div className="rounded-sm border border-border-subtle bg-subtle/70 p-3 space-y-1">
            <div className="text-xs font-semibold uppercase tracking-wider text-ink-muted">
              {t("spec.stage2.uxLabel")}
            </div>
            <p className="text-ink-secondary leading-relaxed m-0">
              {body.ux_or_interaction_design}
            </p>
          </div>
        </div>
      </div>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
        <div className="space-y-1.5">
          <h5 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
            {t("spec.stage2.architectureChanges")}
          </h5>
          <ul className="space-y-1.5 pl-4 m-0 text-ink-secondary">
            {body.architecture_changes.map((change) => (
              <li key={change}>{change}</li>
            ))}
          </ul>
        </div>

        <div className="space-y-1.5">
          <h5 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
            {t("spec.stage2.assumptions")}
          </h5>
          <ul className="space-y-1.5 m-0 p-0 list-none">
            {body.assumptions.map((assumption) => (
              <li
                key={assumption.statement}
                className="flex flex-wrap items-baseline justify-between gap-2 rounded-sm border border-border-subtle bg-subtle/50 px-2.5 py-1.5 text-ink-secondary"
              >
                <span>{assumption.statement}</span>
                <em className="not-italic text-xs font-mono-tabular text-ink-muted">
                  ({assumption.provenance})
                </em>
              </li>
            ))}
          </ul>
        </div>
      </div>

      <div className="space-y-1.5">
        <h5 className="text-xs font-semibold uppercase tracking-wider text-ink-muted m-0">
          {t("spec.stage2.risksAndMitigations")}
        </h5>
        <ul className="space-y-1.5 m-0 p-0 list-none">
          {body.risks_and_mitigations.map((entry) => (
            <li
              key={entry.risk}
              className="rounded-sm border border-border-subtle bg-subtle/50 px-3 py-2 text-ink-secondary"
            >
              <span className="font-medium text-ink">{entry.risk}</span> — {entry.mitigation}
            </li>
          ))}
        </ul>
      </div>

      <div className="flex flex-wrap items-center gap-2 rounded-sm border border-border-subtle bg-elevated/70 px-3 py-2 text-xs text-ink-secondary">
        <Layers className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
        <span className="font-medium text-ink">{t("spec.stage2.estimatedScope")}:</span>
        <Badge tone="accent">{body.estimated_scope.complexity}</Badge>
        <Badge tone="neutral" mono>
          {t("spec.stage2.ticketCount", {
            count: body.estimated_scope.estimated_ticket_count,
          })}
        </Badge>
        <span className="font-mono-tabular text-ink-muted">
          {body.estimated_scope.modules_touched.join(", ")}
        </span>
      </div>
    </div>
  );
}

/** Side-by-side Adopted vs Evidence-Backed Rejected MCP comparison cards. */
export function AdoptedRejectedColumns({
  report,
}: {
  report: ComparisonReport;
}): ReactElement {
  const { t } = useTranslation();

  return (
    <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
      <Card className="border-success-border border-t-2 border-t-success space-y-3">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <CheckCircle2 className="size-4 text-success" strokeWidth={1.75} aria-hidden="true" />
            <h3 className="text-sm font-semibold text-ink m-0">
              {t("spec.stage2.adoptedHeading")}
            </h3>
          </div>
          <Badge tone="success" mono>
            {report.adopted_from_mcp.length}
          </Badge>
        </div>

        {report.adopted_from_mcp.length === 0 ? (
          <p className="text-xs text-ink-muted m-0">{t("spec.stage2.adoptedEmpty")}</p>
        ) : (
          <ul className="adopted space-y-2.5 m-0 p-0 list-none">
            {report.adopted_from_mcp.map((idea) => (
              <li
                key={idea.idea}
                className="rounded-sm border border-success-border/60 bg-success-bg/50 p-3 space-y-1"
              >
                <strong className="block text-sm font-semibold text-ink">{idea.idea}</strong>
                <p className="text-xs text-ink-secondary m-0 leading-relaxed">{idea.rationale}</p>
              </li>
            ))}
          </ul>
        )}
      </Card>

      <Card className="border-danger-border border-t-2 border-t-danger space-y-3">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <XCircle className="size-4 text-danger" strokeWidth={1.75} aria-hidden="true" />
            <h3 className="text-sm font-semibold text-ink m-0">
              {t("spec.stage2.rejectedHeading")}
            </h3>
          </div>
          <Badge tone="danger" mono>
            {report.rejected_from_mcp.length}
          </Badge>
        </div>

        {report.rejected_from_mcp.length === 0 ? (
          <p className="text-xs text-ink-muted m-0">{t("spec.stage2.rejectedEmpty")}</p>
        ) : (
          <ul className="rejected space-y-2.5 m-0 p-0 list-none">
            {report.rejected_from_mcp.map((idea) => (
              <li
                key={idea.idea}
                className="rounded-sm border border-danger-border/60 bg-danger-bg/50 p-3 space-y-1.5"
              >
                <strong className="block text-sm font-semibold text-ink">{idea.idea}</strong>
                <p className="text-xs text-ink-secondary m-0 leading-relaxed">{idea.reason}</p>
                <div className="flex items-center gap-1.5 pt-0.5">
                  <FileCode2
                    className="size-3.5 shrink-0 text-danger"
                    strokeWidth={1.75}
                    aria-hidden="true"
                  />
                  <code className="font-mono-tabular break-all rounded border border-danger-border/70 bg-canvas px-1.5 py-0.5 text-2xs text-ink">
                    {idea.code_reference}
                  </code>
                </div>
              </li>
            ))}
          </ul>
        )}
      </Card>
    </div>
  );
}

/** Compact synthesized proposal summary: `understanding` + `estimated_scope` visible, details collapsed. */
export function SynthesizedSummaryPanel({ body }: { body: ProposalBody }): ReactElement {
  const { t } = useTranslation();

  return (
    <Card className="space-y-3" data-testid="synthesized-summary-panel">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-sm font-semibold text-ink m-0">
          {t("spec.stage2.synthesizedSummary")}
        </h3>
        <div className="flex flex-wrap items-center gap-1.5">
          <Badge tone="accent">{body.estimated_scope.complexity}</Badge>
          <Badge tone="neutral" mono>
            {t("spec.stage2.ticketCount", {
              count: body.estimated_scope.estimated_ticket_count,
            })}
          </Badge>
        </div>
      </div>

      <p className="text-sm text-ink leading-relaxed m-0">{body.understanding}</p>

      {body.estimated_scope.modules_touched.length > 0 && (
        <div className="flex flex-wrap items-center gap-1.5 text-xs text-ink-muted font-mono-tabular">
          <Layers className="size-3.5 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span>{body.estimated_scope.modules_touched.join(", ")}</span>
        </div>
      )}

      <DisclosureCard
        testId="synthesized-proposal-disclosure"
        title={t("spec.stage2.synthesizedDetails")}
      >
        <ProposalView body={body} />
      </DisclosureCard>
    </Card>
  );
}

/** Inline split-panel disclosure for reading raw WorkerProposal and McpProposal side by side. */
export function RawProposalsPanel({ report }: { report: ComparisonReport }): ReactElement {
  const { t } = useTranslation();

  return (
    <DisclosureCard
      testId="raw-proposals-disclosure"
      title={
        <span className="inline-flex items-center gap-2">
          <ShieldCheck className="size-4 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("spec.stage2.rawProposals.heading")}</span>
        </span>
      }
    >
      <div
        id="raw-proposals"
        className="space-y-4"
        role="region"
        aria-label={t("spec.stage2.rawProposals.heading")}
      >
        <div className="grid grid-cols-1 gap-4 lg:grid-cols-2">
          <section
            aria-label="Worker proposal"
            className="rounded-lg border border-border-subtle bg-subtle/40 p-4 space-y-3"
          >
            <div className="flex items-center justify-between">
              <h4 className="text-sm font-semibold text-ink m-0">
                {t("spec.stage2.rawProposals.workerTitle")}
              </h4>
              <Badge tone="info">Local</Badge>
            </div>
            <ProposalView body={report.worker_proposal} />
          </section>

          <section
            aria-label="MCP proposal"
            className="rounded-lg border border-border-subtle bg-subtle/40 p-4 space-y-3"
          >
            <div className="flex items-center justify-between">
              <h4 className="text-sm font-semibold text-ink m-0">
                {t("spec.stage2.rawProposals.mcpTitle")}
              </h4>
              <Badge tone="merge">Blind MCP</Badge>
            </div>
            {report.mcp_proposal === null || report.mcp_proposal === undefined ? (
              <p className="text-xs text-ink-muted m-0">
                {t("spec.stage2.rawProposals.mcpAbsent")}
              </p>
            ) : (
              <ProposalView body={report.mcp_proposal} />
            )}
          </section>
        </div>

        {report.mcp_steelman_strengths.length > 0 && (
          <section
            aria-label="MCP steelman strengths"
            className="rounded-lg border border-accent-border bg-accent-soft/60 p-4 space-y-2"
          >
            <div className="flex items-center gap-2">
              <Sparkles className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
              <h4 className="text-sm font-semibold text-ink m-0">
                {t("spec.stage2.rawProposals.steelmanTitle")}
              </h4>
            </div>
            <ul className="space-y-1 pl-5 m-0 text-sm text-ink-secondary">
              {report.mcp_steelman_strengths.map((strength) => (
                <li key={strength}>{strength}</li>
              ))}
            </ul>
          </section>
        )}
      </div>
    </DisclosureCard>
  );
}
