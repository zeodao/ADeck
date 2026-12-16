import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

export interface UnifiedDiffViewProps {
  diff: string;
  className?: string;
  testId?: string;
}

type DiffLineKind = "file" | "hunk" | "add" | "del" | "ctx";

function classifyLine(line: string): DiffLineKind {
  if (
    line.startsWith("diff --git") ||
    line.startsWith("index ") ||
    line.startsWith("--- ") ||
    line.startsWith("+++ ")
  ) {
    return "file";
  }
  if (line.startsWith("@@")) {
    return "hunk";
  }
  if (line.startsWith("+")) {
    return "add";
  }
  if (line.startsWith("-")) {
    return "del";
  }
  return "ctx";
}

/**
 * Renders a unified Git diff with semantic color bands for file headers, hunks,
 * additions, deletions, and context lines.
 */
export function UnifiedDiffView({
  diff,
  className = "",
  testId,
}: UnifiedDiffViewProps): ReactElement {
  const { t } = useTranslation();

  if (!diff.trim()) {
    return (
      <div
        data-testid={testId}
        className={`rounded-sm border border-border-subtle bg-subtle px-3 py-2 text-xs text-ink-muted ${className}`.trim()}
      >
        {t("markdown.noDiff")}
      </div>
    );
  }

  const lines = diff.split(/\r?\n/);
  let additions = 0;
  let deletions = 0;

  const classified = lines.map((line) => {
    const kind = classifyLine(line);
    if (kind === "add") additions += 1;
    if (kind === "del") deletions += 1;
    return { line, kind };
  });

  return (
    <div data-testid={testId} className={`panel-diff ${className}`.trim()}>
      <div className="panel-diff__header">
        <span className="font-mono text-ink-secondary">git diff</span>
        <span className="inline-flex items-center gap-2 font-mono">
          <span className="text-status-success">
            +{additions} {t("markdown.diffAdditions")}
          </span>
          <span className="text-status-danger">
            -{deletions} {t("markdown.diffDeletions")}
          </span>
        </span>
      </div>
      <div className="panel-diff__scroll" tabIndex={0} role="region" aria-label="Unified diff">
        {classified.map((item, idx) => (
          <span
            key={idx}
            className={`panel-diff__line panel-diff__line--${item.kind}`}
            data-diff-kind={item.kind}
          >
            {item.line || " "}
          </span>
        ))}
      </div>
    </div>
  );
}
