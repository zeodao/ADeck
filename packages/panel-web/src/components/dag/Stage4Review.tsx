import {
  Check,
  CheckCircle2,
  Copy,
  FileDiff,
  GitBranch,
  GitCommitHorizontal,
  RotateCcw,
  ShieldCheck,
  Tag,
  Terminal,
  XCircle,
} from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type {
  AcceptanceBundle,
  AttentionCard,
  AttentionOption,
  ImplementFlowLedgerSnapshot,
  VerifyReport,
} from "../../api/client";
import type { PanelClient } from "../../api/client";
import {
  CARD_OPTION_ACCEPT_AND_MERGE,
  CARD_OPTION_ACCEPT_AND_TAG,
  CARD_OPTION_STAGE4_REJECT_AND_REWORK,
  type ResolveCardRequest,
} from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import { AlertBanner, Badge, Button, Card, EmptyState } from "../ui";
import { AcceptanceGuideCard } from "./AcceptanceGuideCard";

export interface Stage4ReviewProps {
  card: AttentionCard | undefined;
  bundle: AcceptanceBundle | null;
  client: PanelClient | undefined;
  defaultTargetBranch?: string;
  ledger?: ImplementFlowLedgerSnapshot | null | undefined;
  readOnly?: boolean;
}

/** The Stage 4 review: the sanitized `AcceptanceBundle`, target branch, and acceptance actions. */
export function Stage4Review({
  card,
  bundle,
  client,
  defaultTargetBranch,
  ledger,
  readOnly: readOnlyProp = false,
}: Stage4ReviewProps): ReactElement | null {
  const { t } = useTranslation();
  const briefId = card?.brief_id;
  const resolvedDefaultBranch = defaultTargetBranch?.trim() || "main";
  const [targetBranch, setTargetBranch] = useState(resolvedDefaultBranch);
  const [branchTouched, setBranchTouched] = useState(false);

  useEffect(() => {
    setBranchTouched(false);
    setTargetBranch(resolvedDefaultBranch);
  }, [briefId]);

  useEffect(() => {
    if (!branchTouched) {
      setTargetBranch(resolvedDefaultBranch);
    }
  }, [branchTouched, resolvedDefaultBranch]);
  const [reworkFeedback, setReworkFeedback] = useState("");
  const [copiedKey, setCopiedKey] = useState<string | null>(null);
  const [signingOffOption, setSigningOffOption] = useState<string | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  if (card === undefined && bundle === null) {
    return (
      <EmptyState
        icon={<ShieldCheck className="size-5" strokeWidth={1.75} aria-hidden="true" />}
        title={t("workspace.accept.emptyTitle")}
        description={t("workspace.accept.emptyBody")}
        data-testid="stage4-empty"
      />
    );
  }

  const signOffCard = card;
  const readOnly = readOnlyProp || signOffCard === undefined;
  const acceptanceGuide = (ledger?.acceptance_guide_excerpt ?? "").trim();
  const guideHeadKey = bundle?.head_commit_sha ?? ledger?.integration_branch ?? "";
  const guideBriefId = signOffCard?.brief_id ?? bundle?.brief_id ?? "";
  const showEmptyGuideNotice =
    ledger != null && ledger.state === "complete" && acceptanceGuide === "" && !readOnly;
  const acceptanceGuideNode =
    acceptanceGuide !== "" ? (
      <AcceptanceGuideCard
        content={acceptanceGuide}
        briefId={guideBriefId || "unknown"}
        headKey={guideHeadKey}
        defaultOpen
        testId="stage4-acceptance-guide"
      />
    ) : showEmptyGuideNotice ? (
      <AlertBanner tone="info" data-testid="stage4-acceptance-guide-empty">
        {t("dag.acceptanceGuide.missingNotice", { briefId: guideBriefId || "<brief_id>" })}
      </AlertBanner>
    ) : null;

  const mergeOption = signOffCard?.options.find(
    (option) => option.option_id === CARD_OPTION_ACCEPT_AND_MERGE,
  );
  const tagOption = signOffCard?.options.find(
    (option) => option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
  );
  const reworkOption = signOffCard?.options.find(
    (option) => option.option_id === CARD_OPTION_STAGE4_REJECT_AND_REWORK,
  );
  const busy = signingOffOption !== null;
  const trimmedBranch = targetBranch.trim();
  const effectiveTargetBranch = trimmedBranch || "main";
  const integrationBranch =
    bundle?.integration_branch ??
    (signOffCard !== undefined ? `panel/${signOffCard.brief_id}/integration` : "integration");
  const gitLogCommand = `git log --oneline ${effectiveTargetBranch}..${integrationBranch}`;
  const gitDiffCommand = `git diff ${effectiveTargetBranch}..${integrationBranch}`;

  const canMerge = !readOnly && client !== undefined && mergeOption !== undefined && trimmedBranch !== "";
  const canTag = !readOnly && client !== undefined && tagOption !== undefined;
  const canRework =
    !readOnly && client !== undefined && reworkOption !== undefined && reworkFeedback.trim() !== "";

  async function copyCommand(key: string, command: string): Promise<void> {
    try {
      await globalThis.navigator?.clipboard?.writeText(command);
      setCopiedKey(key);
    } catch {
      setCopiedKey(null);
    }
  }

  async function finalizeWith(option: AttentionOption, feedbackNote?: string): Promise<void> {
    if (client === undefined || signOffCard === undefined) return;
    setSigningOffOption(option.option_id);
    setNote(null);
    setError(null);
    const body: ResolveCardRequest = {
      chosen_option_id: option.option_id,
      ...(trimmedBranch === "" ? {} : { target_branch: trimmedBranch }),
      ...(feedbackNote === undefined || feedbackNote === "" ? {} : { note: feedbackNote }),
    };
    try {
      await client.resolveCard(signOffCard.card_id, body);
      const subject = signOffCard.title.split(": ")[1] ?? signOffCard.title;
      if (option.option_id === CARD_OPTION_STAGE4_REJECT_AND_REWORK) {
        setReworkFeedback("");
        setNote(t("dag.stage4.reworkNote", { subject }));
      } else {
        setNote(
          option.option_id === CARD_OPTION_ACCEPT_AND_TAG
            ? t("dag.stage4.taggedNote", { subject })
            : t("dag.stage4.mergedNote", { subject, branch: effectiveTargetBranch }),
        );
      }
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setSigningOffOption(null);
    }
  }

  return (
    <Card className="stage4 space-y-5 border-merge-border border-t-2 border-t-merge" data-testid="stage4" aria-labelledby="stage4-title">
      <div className="flex items-center gap-2">
        <ShieldCheck className="size-5 text-merge" strokeWidth={1.75} aria-hidden="true" />
        <h3 id="stage4-title" className="text-base font-semibold text-ink m-0">
          {t("dag.stage4.title")}
        </h3>
      </div>

      {bundle === null ? (
        <>
          <div
            data-testid="bundle-pending"
            className="rounded-md border border-border-subtle bg-subtle/60 p-4 space-y-1.5"
          >
            <p className="text-sm text-ink m-0">{signOffCard?.question ?? ""}</p>
            <p className="text-xs text-ink-secondary m-0">{t("dag.stage4.pendingNote")}</p>
          </div>
          {acceptanceGuideNode}
        </>
      ) : (
        <BundleReview bundle={bundle} acceptanceGuideNode={acceptanceGuideNode} />
      )}

      <div
        className="rounded-md border border-border-subtle bg-subtle/60 p-3.5 space-y-2.5"
        data-testid="stage4-git-commands"
      >
        <div className="flex items-center gap-2 text-xs font-semibold text-ink-secondary">
          <Terminal className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <span>{t("dag.stage4.gitCommandsHeading")}</span>
        </div>
        <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
          {[
            { key: "log", label: t("dag.stage4.gitLogLabel"), cmd: gitLogCommand },
            { key: "diff", label: t("dag.stage4.gitDiffLabel"), cmd: gitDiffCommand },
          ].map((item) => (
            <div
              key={item.key}
              className="flex items-center justify-between gap-2 rounded-sm border border-border-subtle bg-canvas px-2.5 py-1.5"
            >
              <div className="min-w-0 flex-1 space-y-0.5">
                <span className="block text-2xs font-medium text-ink-muted">{item.label}</span>
                <code className="font-mono-tabular block truncate text-xs text-ink">
                  {item.cmd}
                </code>
              </div>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                aria-label={`${t("common.copy")} ${item.label}`}
                data-testid={`copy-git-${item.key}`}
                onClick={() => void copyCommand(item.key, item.cmd)}
              >
                {copiedKey === item.key ? (
                  <Check className="size-3.5 text-success" strokeWidth={2} aria-hidden="true" />
                ) : (
                  <Copy className="size-3.5" strokeWidth={1.75} aria-hidden="true" />
                )}
                <span>{copiedKey === item.key ? t("dag.stage4.copied") : t("common.copy")}</span>
              </Button>
            </div>
          ))}
        </div>
      </div>

      {readOnly && (
        <AlertBanner tone="info" liveRole="status" data-testid="stage4-readonly-notice">
          {t("workspace.accept.readOnlyNotice")}
        </AlertBanner>
      )}
      {(readOnlyProp || signOffCard !== undefined) && (
      <div
        className={`rounded-md border border-border-strong bg-elevated/70 p-4 space-y-4${readOnly ? " opacity-60" : ""}`}
        aria-disabled={readOnly || undefined}
      >
        <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
          <div className="space-y-1 sm:max-w-xs flex-1">
            <label
              htmlFor="stage4-target-branch"
              className="block text-xs font-medium text-ink-secondary"
            >
              {t("dag.stage4.targetBranchLabel")}
            </label>
            <input
              id="stage4-target-branch"
              name="target-branch"
              type="text"
              value={targetBranch}
              disabled={readOnly || busy}
              onChange={(event) => {
                setBranchTouched(true);
                setTargetBranch(event.target.value);
              }}
              className="font-mono-tabular h-9 w-full rounded-sm border border-border-subtle bg-canvas px-3 text-sm text-ink focus-visible:border-accent disabled:cursor-not-allowed disabled:opacity-60"
            />
          </div>

          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="primary"
              disabled={!canMerge || busy}
              onClick={() => {
                if (mergeOption !== undefined) void finalizeWith(mergeOption);
              }}
            >
              <GitBranch className="size-4" strokeWidth={1.75} aria-hidden="true" />
              <span>
                {signingOffOption === CARD_OPTION_ACCEPT_AND_MERGE
                  ? t("dag.stage4.signingOff")
                  : t("dag.stage4.signOffButton")}
              </span>
            </Button>
            <Button
              variant="secondary"
              disabled={!canTag || busy}
              onClick={() => {
                if (tagOption !== undefined) void finalizeWith(tagOption);
              }}
            >
              <Tag className="size-4" strokeWidth={1.75} aria-hidden="true" />
              <span>
                {signingOffOption === CARD_OPTION_ACCEPT_AND_TAG
                  ? t("dag.stage4.archiving")
                  : t("dag.stage4.acceptTagButton")}
              </span>
            </Button>
          </div>
        </div>

        {(reworkOption !== undefined || readOnlyProp) && (
          <div className="border-t border-border-subtle pt-3 space-y-2">
            <label
              htmlFor="stage4-rework-feedback"
              className="block text-xs font-medium text-ink-secondary"
            >
              {t("dag.stage4.reworkFeedbackLabel")}
            </label>
            <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
              <textarea
                id="stage4-rework-feedback"
                rows={2}
                value={reworkFeedback}
                disabled={readOnly || busy}
                placeholder={t("dag.stage4.reworkFeedbackPlaceholder")}
                onChange={(event) => setReworkFeedback(event.target.value)}
                className="flex-1 rounded-sm border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent resize-y disabled:cursor-not-allowed disabled:opacity-60"
              />
              <Button
                type="button"
                variant="danger"
                disabled={!canRework || busy}
                data-testid="stage4-rework-button"
                onClick={() => {
                  if (reworkOption !== undefined) void finalizeWith(reworkOption, reworkFeedback.trim());
                }}
              >
                <RotateCcw className="size-4" strokeWidth={1.75} aria-hidden="true" />
                <span>
                  {signingOffOption === CARD_OPTION_STAGE4_REJECT_AND_REWORK
                    ? t("dag.stage4.reworking")
                    : t("dag.stage4.reworkButton")}
                </span>
              </Button>
            </div>
          </div>
        )}
      </div>
      )}

      {client !== undefined && mergeOption === undefined && tagOption === undefined && (
        <p className="text-xs text-ink-muted m-0" data-testid="sign-off-unavailable">
          {t("dag.stage4.unavailablePrefix")}{" "}
          <code className="font-mono-tabular">{CARD_OPTION_ACCEPT_AND_MERGE}</code>{" "}
          {t("dag.stage4.unavailableMiddle")}{" "}
          <code className="font-mono-tabular">{CARD_OPTION_ACCEPT_AND_TAG}</code>
          {t("dag.stage4.unavailableSuffix")}
        </p>
      )}

      {note !== null && (
        <AlertBanner tone="success" liveRole="status" data-testid="sign-off-note">
          {note}
        </AlertBanner>
      )}
      {error !== null && (
        <AlertBanner tone="danger" data-testid="sign-off-error">
          {error}
        </AlertBanner>
      )}
    </Card>
  );
}

/** The sanitized bundle: files changed with diff bars, public contract diffs, and verification reports. */
function BundleReview({
  bundle,
  acceptanceGuideNode,
}: {
  bundle: AcceptanceBundle;
  acceptanceGuideNode: ReactElement | null;
}): ReactElement {
  const { t } = useTranslation();
  const maxLines = Math.max(
    1,
    ...bundle.file_diffs.map((file) => file.additions + file.deletions),
  );

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center gap-2 rounded-sm border border-border-subtle bg-subtle/60 px-3 py-2 text-xs text-ink-secondary">
        <GitBranch className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
        <code className="font-mono-tabular text-ink">{bundle.integration_branch}</code>
        <GitCommitHorizontal
          className="size-3.5 text-ink-muted"
          strokeWidth={1.75}
          aria-hidden="true"
        />
        <code className="font-mono-tabular text-ink">{bundle.head_commit_sha}</code>
        <span>—</span>
        <span>
          {t("dag.stage4.bundleSummary", {
            ticketCount: bundle.ticket_reports.length,
            fileCount: bundle.file_diffs.length,
          })}
        </span>
      </div>

      {acceptanceGuideNode}

      {/* Files changed */}
      <div className="space-y-2">
        <div className="flex items-center gap-2">
          <FileDiff className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <h4 className="text-sm font-semibold text-ink m-0">{t("dag.stage4.filesChanged")}</h4>
        </div>
        <div className="overflow-x-auto rounded-md border border-border-subtle">
          <table
            className="w-full border-collapse text-left text-xs"
            data-testid="bundle-files"
          >
            <thead>
              <tr className="border-b border-border-subtle bg-elevated text-ink-secondary">
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.stage4.colPath")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold text-right">
                  {t("dag.stage4.colAdditions")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold text-right">
                  {t("dag.stage4.colDeletions")}
                </th>
                <th scope="col" className="px-3 py-2 font-semibold">
                  {t("dag.stage4.colDiffBar")}
                </th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border-subtle">
              {bundle.file_diffs.map((file) => {
                const total = file.additions + file.deletions;
                const addPct = total === 0 ? 0 : Math.round((file.additions / maxLines) * 100);
                const delPct = total === 0 ? 0 : Math.round((file.deletions / maxLines) * 100);
                return (
                  <tr
                    key={file.path}
                    data-testid={`file-stat-${file.path}`}
                    className="hover:bg-subtle/60"
                  >
                    <td className="font-mono-tabular px-3 py-2 text-ink">{file.path}</td>
                    <td className="font-mono-tabular px-3 py-2 text-right font-semibold text-success">
                      +{file.additions}
                    </td>
                    <td className="font-mono-tabular px-3 py-2 text-right font-semibold text-danger">
                      −{file.deletions}
                    </td>
                    <td className="px-3 py-2 min-w-[110px]">
                      <div
                        className="flex h-2 w-full overflow-hidden rounded-full bg-subtle"
                        aria-hidden="true"
                      >
                        <span
                          className="bg-success h-full"
                          style={{ width: `${addPct}%` }}
                        />
                        <span
                          className="bg-danger h-full"
                          style={{ width: `${delPct}%` }}
                        />
                      </div>
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>

      {/* Public contract changes */}
      <div className="space-y-2">
        <h4 className="text-sm font-semibold text-ink m-0">{t("dag.stage4.contractsHeading")}</h4>
        {bundle.contract_diffs.length === 0 ? (
          <p className="text-xs text-ink-muted m-0">{t("dag.stage4.contractsEmpty")}</p>
        ) : (
          <div className="overflow-x-auto rounded-md border border-border-subtle">
            <table
              className="w-full border-collapse text-left text-xs"
              data-testid="bundle-contracts"
            >
              <thead>
                <tr className="border-b border-border-subtle bg-elevated text-ink-secondary">
                  <th scope="col" className="px-3 py-2 font-semibold">
                    {t("dag.stage4.colContract")}
                  </th>
                  <th scope="col" className="px-3 py-2 font-semibold">
                    {t("dag.stage4.colChange")}
                  </th>
                  <th scope="col" className="px-3 py-2 font-semibold">
                    {t("dag.stage4.colSignature")}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-border-subtle">
                {bundle.contract_diffs.map((diff, index) => {
                  const changeTone =
                    diff.change.includes("add")
                      ? "success"
                      : diff.change.includes("remove")
                        ? "danger"
                        : "info";
                  return (
                    <tr
                      key={`${diff.path}-${diff.item_path}`}
                      data-testid={`contract-diff-${index}`}
                      className="hover:bg-subtle/60"
                    >
                      <td className="font-mono-tabular px-3 py-2 text-ink">
                        {diff.path} · {diff.item_path}
                      </td>
                      <td className="px-3 py-2">
                        <Badge tone={changeTone}>{diff.change}</Badge>
                      </td>
                      <td className="px-3 py-2">
                        <code className="font-mono-tabular block rounded border border-border-subtle bg-subtle px-2 py-1 text-2xs text-ink">
                          {diff.before_signature ?? "—"} → {diff.after_signature ?? "—"}
                        </code>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>

      {/* Verification reports */}
      <div className="space-y-3">
        <div className="flex items-center gap-2">
          <Terminal className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
          <h4 className="text-sm font-semibold text-ink m-0">
            {t("dag.stage4.verificationHeading")}
          </h4>
        </div>
        <div className="space-y-3" data-testid="bundle-reports">
          {[...bundle.ticket_reports, bundle.global_verify_report].map((report) => (
            <VerifyReportTable
              key={`${report.ticket_id ?? "global"}-${report.phase}`}
              report={report}
            />
          ))}
        </div>
      </div>
    </div>
  );
}

function VerifyReportTable({ report }: { report: VerifyReport }): ReactElement {
  const { t } = useTranslation();
  const key = report.ticket_id ?? "global";
  const phaseText =
    report.phase === "phase_a"
      ? t("dag.stage4.phaseA")
      : report.phase === "phase_b"
        ? t("dag.stage4.phaseB")
        : t("dag.stage4.globalAcceptance");

  return (
    <div className="overflow-x-auto rounded-md border border-border-subtle">
      <table
        className="verify-report w-full border-collapse text-left text-xs"
        data-testid={`verify-report-${key}-${report.phase}`}
      >
        <caption className="bg-elevated px-3 py-2 text-left text-xs font-semibold text-ink border-b border-border-subtle">
          <span className="inline-flex items-center gap-2">
            {report.passed ? (
              <CheckCircle2 className="size-3.5 text-success" strokeWidth={2} aria-hidden="true" />
            ) : (
              <XCircle className="size-3.5 text-danger" strokeWidth={2} aria-hidden="true" />
            )}
            <span>
              {report.ticket_id ?? t("dag.stage4.globalAcceptance")} · {phaseText} ·{" "}
              {report.passed ? t("dag.stage4.passed") : t("dag.stage4.failed")}
            </span>
          </span>
        </caption>
        <thead>
          <tr className="border-b border-border-subtle bg-subtle/60 text-ink-secondary">
            <th scope="col" className="px-3 py-2 font-semibold">
              {t("dag.stage4.colCommand")}
            </th>
            <th scope="col" className="px-3 py-2 font-semibold">
              {t("dag.stage4.colExitCode")}
            </th>
            <th scope="col" className="px-3 py-2 font-semibold">
              {t("dag.stage4.colDuration")}
            </th>
            <th scope="col" className="px-3 py-2 font-semibold">
              {t("dag.stage4.colLogTail")}
            </th>
          </tr>
        </thead>
        <tbody className="divide-y divide-border-subtle">
          {report.results.map((result, index) => (
            <tr
              key={`${result.command}-${index}`}
              data-testid={`verify-result-${key}-${index}`}
              className="hover:bg-subtle/60 align-top"
            >
              <td
                className="font-mono-tabular px-3 py-2 text-ink"
                data-testid={`verify-command-${key}-${index}`}
              >
                {result.command}
              </td>
              <td className="px-3 py-2" data-testid={`verify-exit-${key}-${index}`}>
                <Badge tone={result.exit_code === 0 ? "success" : "danger"} mono>
                  {result.exit_code}
                </Badge>
              </td>
              <td className="font-mono-tabular px-3 py-2 text-ink-secondary whitespace-nowrap">
                {formatDuration(result.duration_ms)}
              </td>
              <td className="px-3 py-2">
                {result.log_tail === "" ? (
                  t("common.noneDash")
                ) : (
                  <details className="log-tail" data-testid={`verify-log-${key}-${index}`}>
                    <summary className="cursor-pointer font-medium text-accent hover:underline">
                      {t("dag.stage4.viewLogTail")}
                    </summary>
                    <pre className="font-mono-tabular mt-2 max-h-52 overflow-auto rounded-sm border border-border-strong bg-canvas p-2.5 text-2xs text-ink">
                      {result.log_tail}
                    </pre>
                  </details>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function formatDuration(durationMs: number): string {
  if (durationMs < 1_000) return `${durationMs} ms`;
  const seconds = durationMs / 1_000;
  if (seconds < 60) return `${seconds.toFixed(1)} s`;
  return `${Math.round(seconds)} s`;
}
