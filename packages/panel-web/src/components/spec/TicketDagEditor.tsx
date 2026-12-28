import { AlertCircle, GitBranch, Plus, Trash2 } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { TicketDAGDraft } from "../../api/client";
import { Badge, Button, DisclosureCard } from "../ui";

export interface TicketTextFields {
  title: string;
  objective: string;
  acceptance_criteria: string;
  depends_on: string;
  verify_cmds: string;
  owned_paths: string;
}

export type DagText = Record<string, TicketTextFields>;

export interface TicketDagEditorProps {
  draft: TicketDAGDraft;
  text: DagText;
  onChange: (next: DagText) => void;
  onAddTicket: () => void;
  onDeleteTicket: (ticketId: string) => void;
  errorCount?: number;
  readOnly?: boolean;
}

const EMPTY_FIELDS: TicketTextFields = {
  title: "",
  objective: "",
  acceptance_criteria: "",
  depends_on: "",
  verify_cmds: "",
  owned_paths: "",
};

/**
 * Structured `TicketDAGDraft` card editor supporting full CRUD (`title`, `objective`,
 * `acceptance_criteria`, `depends_on`, `verify_cmds`, `owned_paths`, plus add/delete tickets)
 * and inline per-ticket validation diagnostics.
 */
export function TicketDagEditor({
  draft,
  text,
  onChange,
  onAddTicket,
  onDeleteTicket,
  errorCount = 0,
  readOnly = false,
}: TicketDagEditorProps): ReactElement {
  const { t } = useTranslation();
  const depCount = draft.tickets.reduce((sum, ticket) => sum + ticket.depends_on.length, 0);

  function edit(ticketId: string, field: keyof TicketTextFields, value: string): void {
    if (readOnly) return;
    const current = text[ticketId] ?? EMPTY_FIELDS;
    onChange({ ...text, [ticketId]: { ...current, [field]: value } });
  }

  return (
    <DisclosureCard
      defaultOpen={errorCount > 0}
      testId="ticket-dag-disclosure"
      title={
        <span className="inline-flex items-center gap-2">
          <GitBranch className="size-4 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("spec.stage2.ticketDag.heading")}</span>
        </span>
      }
      meta={
        <Badge tone={errorCount > 0 ? "danger" : "neutral"} mono data-testid="ticket-dag-summary">
          {errorCount > 0
            ? t("spec.stage2.ticketDag.summaryWithErrors", {
                tickets: draft.tickets.length,
                deps: depCount,
                errors: errorCount,
              })
            : t("spec.stage2.ticketDag.summary", {
                tickets: draft.tickets.length,
                deps: depCount,
              })}
        </Badge>
      }
      description={t("spec.stage2.ticketDag.hint")}
    >
      <div className="space-y-3">
        {draft.tickets.map((ticket) => {
          const fields = text[ticket.ticket_id] ?? {
            title: ticket.title,
            objective: ticket.objective,
            acceptance_criteria: ticket.acceptance_criteria.join("\n"),
            depends_on: ticket.depends_on.join(", "),
            verify_cmds: ticket.verify_cmds.join("\n"),
            owned_paths: ticket.owned_paths.join("\n"),
          };
          const emptyVerify =
            ticket.verify_cmds.length === 0 ||
            ticket.verify_cmds.some((cmd) => cmd.trim() === "");
          const emptyOwned =
            ticket.owned_paths.length === 0 ||
            ticket.owned_paths.some((glob) => glob.trim() === "");
          const hasError = emptyVerify || emptyOwned;

          return (
            <div
              key={ticket.ticket_id}
              data-testid={`ticket-draft-${ticket.ticket_id}`}
              className={`@container rounded-md border p-3.5 space-y-3 ${
                hasError
                  ? "border-danger-border bg-danger-bg/30"
                  : "border-border-subtle bg-subtle/60"
              }`}
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-1 flex-wrap items-center gap-2 min-w-0">
                  <Badge tone="accent" mono className="shrink-0">
                    {ticket.ticket_id}
                  </Badge>
                  <input
                    type="text"
                    disabled={readOnly}
                    aria-label={t("spec.stage2.ticketDag.titleAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={fields.title}
                    onChange={(event) => edit(ticket.ticket_id, "title", event.target.value)}
                    placeholder={t("spec.stage2.ticketDag.titlePlaceholder")}
                    className="min-w-[180px] flex-1 rounded-sm border border-border-subtle bg-canvas px-2.5 py-1 text-sm font-semibold text-ink focus-visible:border-accent disabled:opacity-60"
                  />
                </div>

                {!readOnly && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    aria-label={t("spec.stage2.ticketDag.deleteAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    onClick={() => onDeleteTicket(ticket.ticket_id)}
                  >
                    <Trash2 className="size-3.5 text-danger" strokeWidth={1.75} aria-hidden="true" />
                    <span>{t("spec.stage2.ticketDag.deleteButton")}</span>
                  </Button>
                )}
              </div>

              <div className="grid grid-cols-1 gap-3 @md:grid-cols-2">
                <div className="space-y-1">
                  <span className="block text-xs font-medium text-ink-secondary">
                    {t("spec.stage2.ticketDag.colObjective")}
                  </span>
                  <textarea
                    rows={2}
                    disabled={readOnly}
                    aria-label={t("spec.stage2.ticketDag.objectiveAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={fields.objective}
                    onChange={(event) => edit(ticket.ticket_id, "objective", event.target.value)}
                    className="w-full rounded-sm border border-border-subtle bg-canvas px-2.5 py-1.5 text-xs text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                  />
                </div>

                <div className="space-y-1">
                  <span className="block text-xs font-medium text-ink-secondary">
                    {t("spec.stage2.ticketDag.colAcceptanceCriteria")}
                  </span>
                  <textarea
                    rows={2}
                    disabled={readOnly}
                    aria-label={t("spec.stage2.ticketDag.acceptanceAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={fields.acceptance_criteria}
                    onChange={(event) =>
                      edit(ticket.ticket_id, "acceptance_criteria", event.target.value)
                    }
                    className="w-full rounded-sm border border-border-subtle bg-canvas px-2.5 py-1.5 text-xs text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                  />
                </div>
              </div>

              <div className="space-y-1">
                <span className="block text-xs font-medium text-ink-secondary">
                  {t("spec.stage2.ticketDag.colDependsOn")}
                </span>
                <input
                  type="text"
                  disabled={readOnly}
                  aria-label={t("spec.stage2.ticketDag.dependsAria", {
                    ticketId: ticket.ticket_id,
                  })}
                  value={fields.depends_on}
                  placeholder={t("spec.stage2.ticketDag.dependsPlaceholder")}
                  onChange={(event) => edit(ticket.ticket_id, "depends_on", event.target.value)}
                  className="font-mono-tabular w-full rounded-sm border border-border-subtle bg-canvas px-2.5 py-1.5 text-xs text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
                />
              </div>

              <div className="grid grid-cols-1 gap-3 @md:grid-cols-2">
                <div className="space-y-1">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-medium text-ink-secondary">
                      {t("spec.stage2.ticketDag.colVerifyCmds")}
                    </span>
                    {emptyVerify && (
                      <span className="inline-flex items-center gap-1 text-2xs font-medium text-danger">
                        <AlertCircle className="size-3" strokeWidth={1.75} aria-hidden="true" />
                        <span>verify_cmds</span>
                      </span>
                    )}
                  </div>
                  <textarea
                    rows={3}
                    disabled={readOnly}
                    aria-label={t("spec.stage2.ticketDag.verifyAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={fields.verify_cmds}
                    onChange={(event) => edit(ticket.ticket_id, "verify_cmds", event.target.value)}
                    className={`font-mono-tabular w-full rounded-sm border bg-canvas px-2.5 py-2 text-xs text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60 ${
                      emptyVerify ? "border-danger" : "border-border-subtle"
                    }`}
                  />
                </div>

                <div className="space-y-1">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-medium text-ink-secondary">
                      {t("spec.stage2.ticketDag.colOwnedPaths")}
                    </span>
                    {emptyOwned && (
                      <span className="inline-flex items-center gap-1 text-2xs font-medium text-danger">
                        <AlertCircle className="size-3" strokeWidth={1.75} aria-hidden="true" />
                        <span>owned_paths</span>
                      </span>
                    )}
                  </div>
                  <textarea
                    rows={3}
                    disabled={readOnly}
                    aria-label={t("spec.stage2.ticketDag.ownedAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={fields.owned_paths}
                    onChange={(event) => edit(ticket.ticket_id, "owned_paths", event.target.value)}
                    className={`font-mono-tabular w-full rounded-sm border bg-canvas px-2.5 py-2 text-xs text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60 ${
                      emptyOwned ? "border-danger" : "border-border-subtle"
                    }`}
                  />
                </div>
              </div>
            </div>
          );
        })}

        {!readOnly && (
          <div className="flex justify-end pt-1">
            <Button
              type="button"
              variant="secondary"
              size="sm"
              data-testid="add-ticket-button"
              onClick={onAddTicket}
            >
              <Plus className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
              <span>{t("spec.stage2.ticketDag.addButton")}</span>
            </Button>
          </div>
        )}
      </div>
    </DisclosureCard>
  );
}
