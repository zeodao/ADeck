import { Cpu, FolderTree, Lock, RefreshCw, Terminal, Zap } from "lucide-react";
import { useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient, RepoBaselineFacts, ModuleTopologyEntry } from "../../api/client";
import type { BriefSummary } from "../../api/hub_rest";
import { messageOf } from "../../lib/format";
import { AlertBanner, Badge, Button, Card, LoadingState } from "../ui";

const INPUT_CLASS =
  "w-full rounded-lg border border-border-subtle bg-canvas px-3 py-2 text-sm text-ink placeholder:text-ink-muted focus-visible:border-accent focus-visible:outline-2 focus-visible:outline-accent";

export interface Stage1FormProps {
  client: PanelClient;
  projectId: string;
  facts: RepoBaselineFacts | null;
  now: () => number;
  onFrozen: (brief: BriefSummary) => void;
  onRefreshBaseline?: () => Promise<void>;
}

/** Stage 1: two-column `RepoBaselineFacts` (left) + `RequirementBrief` form (right). */
export function Stage1Form({
  client,
  projectId,
  facts,
  now,
  onFrozen,
  onRefreshBaseline,
}: Stage1FormProps): ReactElement {
  const { t } = useTranslation();
  const [title, setTitle] = useState("");
  const [goal, setGoal] = useState("");
  const [constraints, setConstraints] = useState("");
  const [targetModules, setTargetModules] = useState<string[]>([]);
  const [fastTrack, setFastTrack] = useState(false);
  const [freezing, setFreezing] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState<string | null>(null);

  async function refreshBaseline(): Promise<void> {
    if (onRefreshBaseline === undefined) return;
    setError(null);
    setRefreshing(true);
    try {
      await onRefreshBaseline();
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setRefreshing(false);
    }
  }

  function toggleModule(path: string): void {
    setTargetModules((picked) =>
      picked.includes(path) ? picked.filter((entry) => entry !== path) : [...picked, path],
    );
  }

  async function freeze(): Promise<void> {
    if (facts === null) return;
    setFreezing(true);
    setError(null);
    try {
      const reply = await client.createBrief(projectId, {
        brief: {
          brief_id: newBriefId(),
          project_id: projectId,
          title: title.trim(),
          goal: goal.trim(),
          constraints: splitLines(constraints),
          target_modules: targetModules,
          fast_track: fastTrack,
          created_at_ms: now(),
        },
        head_commit_sha: facts.head_commit_sha,
      });
      onFrozen(reply.brief);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setFreezing(false);
    }
  }

  return (
    <section className="space-y-4" aria-labelledby="stage1-title">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 id="stage1-title" className="text-base font-semibold text-ink m-0">
          {t("spec.stage1.title")}
        </h2>
        <div className="flex flex-wrap items-center gap-2">
          {facts !== null && (
            <Badge tone="neutral" mono>
              HEAD {facts.head_commit_sha.slice(0, 7)}
            </Badge>
          )}
          <Button
            type="button"
            variant="secondary"
            size="sm"
            data-testid="refresh-baseline-btn"
            disabled={refreshing || onRefreshBaseline === undefined}
            onClick={() => void refreshBaseline()}
          >
            <RefreshCw
              className={`size-3.5 ${refreshing ? "motion-safe:animate-spin" : ""}`}
              strokeWidth={1.75}
              aria-hidden="true"
            />
            <span>
              {refreshing
                ? t("spec.stage1.refreshingBaseline")
                : t("spec.stage1.refreshBaseline")}
            </span>
          </Button>
        </div>
      </div>

      {facts === null ? (
        <LoadingState message={t("spec.stage1.waitingBaseline")} />
      ) : (
        <div className="grid grid-cols-1 gap-5 lg:grid-cols-12 items-start">
          {/* Left column: RepoBaselineFacts */}
          <div className="space-y-4 lg:col-span-5">
            <Card className="space-y-4">
              <div className="space-y-1.5">
                <div className="flex items-center gap-2">
                  <FolderTree className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-sm font-semibold text-ink m-0">
                    {t("spec.stage1.modulesHeading")}
                  </h3>
                </div>
                <p className="text-xs text-ink-secondary m-0">{t("spec.stage1.modulesHint")}</p>
              </div>

              <ul
                className="module-tree space-y-2 m-0 p-0 list-none"
                aria-label="Module topology"
              >
                {facts.module_topology.map((module) => (
                  <li key={module.path}>
                    <ModulePicker
                      module={module}
                      picked={targetModules.includes(module.path)}
                      onToggle={toggleModule}
                    />
                  </li>
                ))}
              </ul>

              <div className="space-y-2 border-t border-border-subtle pt-3">
                <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-secondary">
                  <Cpu className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-xs font-semibold text-ink-secondary m-0">
                    {t("spec.stage1.techStackHeading")}
                  </h3>
                </div>
                <ul className="flex flex-wrap gap-1.5 m-0 p-0 list-none" aria-label="Tech stack">
                  {facts.tech_stack.map((entry) => (
                    <li key={entry}>
                      <Badge tone="neutral">{entry}</Badge>
                    </li>
                  ))}
                </ul>
              </div>

              <div className="space-y-2 border-t border-border-subtle pt-3">
                <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-secondary">
                  <Terminal className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
                  <h3 className="text-xs font-semibold text-ink-secondary m-0">
                    {t("spec.stage1.commandsHeading")}
                  </h3>
                </div>
                <ul
                  className="space-y-1.5 m-0 p-0 list-none"
                  aria-label={t("spec.stage1.commandsAria")}
                >
                  {facts.build_and_test_cmds.map((command) => (
                    <li key={command}>
                      <code className="font-mono-tabular block rounded-lg border border-border-subtle bg-subtle px-2.5 py-1.5 text-xs text-ink">
                        {command}
                      </code>
                    </li>
                  ))}
                </ul>
              </div>
            </Card>
          </div>

          {/* Right column: RequirementBrief Form */}
          <div className="lg:col-span-7">
            <Card>
              <form
                className="brief-draft space-y-4"
                onSubmit={(event) => {
                  event.preventDefault();
                  void freeze();
                }}
              >
                <h3 className="text-base font-semibold text-ink m-0">
                  {t("spec.stage1.briefHeading")}
                </h3>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-title"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.titleLabel")}
                  </label>
                  <input
                    id="brief-title"
                    name="brief-title"
                    placeholder={t("spec.stage1.titlePlaceholder")}
                    value={title}
                    onChange={(event) => setTitle(event.target.value)}
                    className={`${INPUT_CLASS} h-9`}
                  />
                </div>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-goal"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.goalLabel")}
                  </label>
                  <textarea
                    id="brief-goal"
                    name="brief-goal"
                    rows={4}
                    placeholder={t("spec.stage1.goalPlaceholder")}
                    value={goal}
                    onChange={(event) => setGoal(event.target.value)}
                    className={INPUT_CLASS}
                  />
                </div>

                <div className="space-y-1.5">
                  <label
                    htmlFor="brief-constraints"
                    className="block text-xs font-medium text-ink-secondary"
                  >
                    {t("spec.stage1.constraintsLabel")}
                  </label>
                  <textarea
                    id="brief-constraints"
                    name="brief-constraints"
                    rows={3}
                    placeholder={t("spec.stage1.constraintsPlaceholder")}
                    value={constraints}
                    onChange={(event) => setConstraints(event.target.value)}
                    className={`${INPUT_CLASS} font-mono-tabular text-xs`}
                  />
                </div>

                <div
                  className={`rounded-md border p-3.5 transition-colors ${
                    fastTrack
                      ? "border-accent-border bg-accent-soft"
                      : "border-border-subtle bg-subtle/60"
                  }`}
                >
                  <label
                    htmlFor="brief-fast-track"
                    className="flex items-center gap-2.5 cursor-pointer text-sm font-semibold text-ink"
                  >
                    <input
                      id="brief-fast-track"
                      name="brief-fast-track"
                      type="checkbox"
                      checked={fastTrack}
                      onChange={(event) => setFastTrack(event.target.checked)}
                      className="size-4 accent-accent"
                    />
                    <Zap className="size-4 text-accent" strokeWidth={1.75} aria-hidden="true" />
                    <span>{t("spec.stage1.fastTrackLabel")}</span>
                  </label>
                  <p className="mt-1.5 pl-6 text-xs text-ink-secondary m-0 leading-relaxed">
                    {t("spec.stage1.fastTrackHint")}
                  </p>
                </div>

                <div className="flex items-center justify-end pt-1">
                  <Button
                    type="submit"
                    variant="primary"
                    disabled={freezing || title.trim() === "" || goal.trim() === ""}
                  >
                    <Lock className="size-4" strokeWidth={1.75} aria-hidden="true" />
                    <span>
                      {freezing ? t("spec.stage1.freezing") : t("spec.stage1.freezeButton")}
                    </span>
                  </Button>
                </div>
              </form>

              {error !== null && (
                <div className="mt-3">
                  <AlertBanner tone="danger">{error}</AlertBanner>
                </div>
              )}
            </Card>
          </div>
        </div>
      )}
    </section>
  );
}

/** Read-only Discuss tab for an already-frozen brief. */
export function DiscussReadOnlyView({ brief }: { brief: BriefSummary }): ReactElement {
  const { t } = useTranslation();
  const req = brief.requirement;

  return (
    <Card className="space-y-4" data-testid="discuss-readonly-view">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-base font-semibold text-ink m-0">{t("workspace.discuss.title")}</h2>
        <Badge tone={req.fast_track ? "accent" : "neutral"}>
          {t("workspace.discuss.fastTrackLabel")}:{" "}
          {req.fast_track ? t("workspace.discuss.yes") : t("workspace.discuss.no")}
        </Badge>
      </div>

      <div className="space-y-1">
        <div className="text-xs font-medium text-ink-muted">{t("workspace.discuss.goalLabel")}</div>
        <p className="text-sm text-ink whitespace-pre-wrap m-0">{req.goal}</p>
      </div>

      <div className="space-y-1.5">
        <div className="text-xs font-medium text-ink-muted">
          {t("workspace.discuss.modulesLabel")}
        </div>
        {req.target_modules.length === 0 ? (
          <p className="text-xs text-ink-muted m-0">{t("workspace.discuss.none")}</p>
        ) : (
          <ul className="flex flex-wrap gap-1.5 m-0 p-0 list-none">
            {req.target_modules.map((mod) => (
              <li key={mod}>
                <Badge tone="neutral" mono>
                  {mod}
                </Badge>
              </li>
            ))}
          </ul>
        )}
      </div>

      <div className="space-y-1.5">
        <div className="text-xs font-medium text-ink-muted">
          {t("workspace.discuss.constraintsLabel")}
        </div>
        {req.constraints.length === 0 ? (
          <p className="text-xs text-ink-muted m-0">{t("workspace.discuss.none")}</p>
        ) : (
          <ul className="space-y-1 m-0 pl-4 text-xs text-ink-secondary">
            {req.constraints.map((c, idx) => (
              <li key={`${c}-${idx}`}>{c}</li>
            ))}
          </ul>
        )}
      </div>
    </Card>
  );
}

function ModulePicker({
  module,
  picked,
  onToggle,
}: {
  module: ModuleTopologyEntry;
  picked: boolean;
  onToggle: (path: string) => void;
}): ReactElement {
  const { t } = useTranslation();

  return (
    <label
      className={`flex items-start gap-2.5 rounded-lg border p-2.5 text-xs cursor-pointer transition-colors ${
        picked
          ? "border-accent-border bg-accent-soft"
          : "border-border-subtle bg-subtle/60 hover:border-border-strong"
      }`}
    >
      <input
        type="checkbox"
        checked={picked}
        onChange={() => onToggle(module.path)}
        className="mt-0.5 size-4 shrink-0 accent-accent"
      />
      <span className="min-w-0 flex-1 space-y-1">
        <span className="block text-ink leading-snug">
          <code className="font-mono-tabular font-semibold text-ink">{module.path}</code> —{" "}
          <span className="text-ink-secondary">{module.summary}</span>
        </span>
        {module.depends_on.length > 0 && (
          <span className="depends block text-2xs text-ink-muted font-mono-tabular">
            {t("spec.stage1.moduleDependsOn", { deps: module.depends_on.join(", ") })}
          </span>
        )}
      </span>
    </label>
  );
}

function newBriefId(): string {
  const random = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random()}`;
  return `brief_${random}`;
}

function splitLines(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}
