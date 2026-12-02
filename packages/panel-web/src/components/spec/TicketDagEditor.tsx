import { AlertCircle, GitBranch } from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { TicketDAGDraft } from "../../api/client";
import { Badge, Card } from "../ui";

export type DagText = Record<string, { verify_cmds: string; owned_paths: string }>;

export interface TicketDagEditorProps {
  draft: TicketDAGDraft;
  text: DagText;
  onChange: (next: DagText) => void;
}

/**
 * Structured `TicketDAGDraft` card editor with monospace `verify_cmds` and `owned_paths` editors
 * and inline per-ticket validation diagnostics.
 */
export function TicketDagEditor({
  draft,
  text,
  onChange,
}: TicketDagEditorProps): ReactElement {
  const { t } = useTranslation();

  function edit(
    ticketId: string,
    field: "verify_cmds" | "owned_paths",
    value: string,
  ): void {
    const current = text[ticketId] ?? { verify_cmds: "", owned_paths: "" };
    onChange({ ...text, [ticketId]: { ...current, [field]: value } });
  }

  return (
    <Card className="space-y-4">
      <div className="space-y-1">
        <div className="flex items-center gap-2">
          <GitBranch className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <h3 className="text-sm font-semibold text-ink m-0">
            {t("spec.stage2.ticketDag.heading")}
          </h3>
          <Badge tone="neutral" mono>
            {draft.tickets.length}
          </Badge>
        </div>
        <p className="text-xs text-ink-secondary m-0">{t("spec.stage2.ticketDag.hint")}</p>
      </div>

      <div className="space-y-3">
        {draft.tickets.map((ticket) => {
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
              className={`@container rounded-[10px] border p-3.5 space-y-3 ${
                hasError
                  ? "border-danger-border bg-danger-bg/30"
                  : "border-border-subtle bg-subtle/60"
              }`}
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex flex-wrap items-center gap-2">
                  <Badge tone="accent" mono>
                    {ticket.ticket_id}
                  </Badge>
                  <strong className="text-sm font-semibold text-ink">{ticket.title}</strong>
                </div>
                <div className="flex flex-wrap items-center gap-1.5 text-xs text-ink-muted">
                  <span>{t("spec.stage2.ticketDag.colDependsOn")}:</span>
                  {ticket.depends_on.length === 0 ? (
                    <span>{t("common.noneDash")}</span>
                  ) : (
                    ticket.depends_on.map((dep) => (
                      <Badge key={dep} tone="neutral" mono>
                        {dep}
                      </Badge>
                    ))
                  )}
                </div>
              </div>

              <div className="grid grid-cols-1 gap-3 @md:grid-cols-2">
                <div className="space-y-1">
                  <div className="flex items-center justify-between">
                    <span className="text-xs font-medium text-ink-secondary">
                      {t("spec.stage2.ticketDag.colVerifyCmds")}
                    </span>
                    {emptyVerify && (
                      <span className="inline-flex items-center gap-1 text-[11px] font-medium text-danger">
                        <AlertCircle className="size-3" strokeWidth={1.75} aria-hidden="true" />
                        <span>verify_cmds</span>
                      </span>
                    )}
                  </div>
                  <textarea
                    rows={3}
                    aria-label={t("spec.stage2.ticketDag.verifyAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={text[ticket.ticket_id]?.verify_cmds ?? ""}
                    onChange={(event) =>
                      edit(ticket.ticket_id, "verify_cmds", event.target.value)
                    }
                    className={`font-mono-tabular w-full rounded-[8px] border bg-canvas px-2.5 py-2 text-xs text-ink focus-visible:border-accent ${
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
                      <span className="inline-flex items-center gap-1 text-[11px] font-medium text-danger">
                        <AlertCircle className="size-3" strokeWidth={1.75} aria-hidden="true" />
                        <span>owned_paths</span>
                      </span>
                    )}
                  </div>
                  <textarea
                    rows={3}
                    aria-label={t("spec.stage2.ticketDag.ownedAria", {
                      ticketId: ticket.ticket_id,
                    })}
                    value={text[ticket.ticket_id]?.owned_paths ?? ""}
                    onChange={(event) => edit(ticket.ticket_id, "owned_paths", event.target.value)}
                    className={`font-mono-tabular w-full rounded-[8px] border bg-canvas px-2.5 py-2 text-xs text-ink focus-visible:border-accent ${
                      emptyOwned ? "border-danger" : "border-border-subtle"
                    }`}
                  />
                </div>
              </div>
            </div>
          );
        })}
      </div>
    </Card>
  );
}
