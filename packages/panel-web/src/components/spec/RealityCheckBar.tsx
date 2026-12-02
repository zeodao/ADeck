import {
  AlertTriangle,
  CheckCircle2,
  GitPullRequestArrow,
  HelpCircle,
  OctagonAlert,
  XCircle,
} from "lucide-react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { ComparisonReport, RealityVerdict } from "../../api/client";

export interface RealityCheckBarProps {
  report: ComparisonReport;
  counts: Record<RealityVerdict, number>;
}

/** Conclusion-first horizontal Reality Check KPI strip with tabular-nums counters. */
export function RealityCheckBar({ report, counts }: RealityCheckBarProps): ReactElement {
  const { t } = useTranslation();

  const items: {
    testId: string;
    label: string;
    count: number;
    toneClass: string;
    icon: typeof CheckCircle2;
  }[] = [
    {
      testId: "stat-verified",
      label: t("spec.stage2.reality.verified"),
      count: counts.verified,
      toneClass: "border-success-border bg-success-bg/70 text-success",
      icon: CheckCircle2,
    },
    {
      testId: "stat-conflict",
      label: t("spec.stage2.reality.conflict"),
      count: counts.conflict,
      toneClass: "border-danger-border bg-danger-bg/70 text-danger",
      icon: XCircle,
    },
    {
      testId: "stat-infeasible",
      label: t("spec.stage2.reality.infeasible"),
      count: counts.infeasible,
      toneClass: "border-danger-border bg-danger-bg/70 text-danger",
      icon: OctagonAlert,
    },
    ...(counts.missing_dep > 0
      ? [
          {
            testId: "stat-missing-dep",
            label: t("spec.stage2.reality.missingDep"),
            count: counts.missing_dep,
            toneClass: "border-warning-border bg-warning-bg/70 text-warning",
            icon: AlertTriangle,
          },
        ]
      : []),
    {
      testId: "stat-adopted",
      label: t("spec.stage2.reality.adopted"),
      count: report.adopted_from_mcp.length,
      toneClass: "border-accent-border bg-accent-soft/70 text-accent",
      icon: GitPullRequestArrow,
    },
    {
      testId: "stat-open-questions",
      label: t("spec.stage2.reality.openQuestions"),
      count: report.open_questions.length,
      toneClass: "border-info-border bg-info-bg/70 text-info",
      icon: HelpCircle,
    },
  ];

  return (
    <ul
      className="grid grid-cols-2 gap-2.5 sm:grid-cols-3 lg:grid-cols-6 m-0 p-0 list-none"
      aria-label={t("spec.stage2.reality.ariaLabel")}
    >
      {items.map(({ testId, label, count, toneClass, icon: Icon }) => (
        <li
          key={testId}
          data-testid={testId}
          className={`flex flex-col justify-between gap-1 rounded-[10px] border p-3 ${toneClass}`}
        >
          <div className="flex items-center justify-between gap-1.5 text-xs font-medium text-ink-secondary">
            <span>{label}</span>
            <Icon className="size-3.5 shrink-0" strokeWidth={1.75} aria-hidden="true" />
          </div>{" "}
          <strong className="font-mono-tabular text-2xl font-semibold tracking-tight text-ink">
            {count}
          </strong>
        </li>
      ))}
    </ul>
  );
}
