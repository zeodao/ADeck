import { useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";

export interface ExpandableTextProps {
  text: string;
  /** Character threshold above which the Show more / Show less toggle renders. */
  threshold?: number;
  /** Tailwind line-clamp class applied when collapsed (default: `line-clamp-6`). */
  clampClass?: string;
  className?: string;
  testId?: string;
}

/** Clamps long prose with an accessible Show more / Show less toggle. */
export function ExpandableText({
  text,
  threshold = 240,
  clampClass = "line-clamp-6",
  className = "text-sm text-ink-secondary leading-relaxed whitespace-pre-wrap m-0",
  testId,
}: ExpandableTextProps): ReactElement {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const needsClamp = text.length > threshold || text.split("\n").length > 6;

  return (
    <div className="space-y-1">
      <p
        data-testid={testId}
        className={`${className} ${needsClamp && !expanded ? clampClass : ""}`.trim()}
      >
        {text}
      </p>
      {needsClamp && (
        <button
          type="button"
          aria-expanded={expanded}
          onClick={() => setExpanded((current) => !current)}
          className="border-0 bg-transparent p-0 text-xs font-medium text-accent hover:underline cursor-pointer"
        >
          {expanded ? t("inbox.showLess") : t("inbox.showMore")}
        </button>
      )}
    </div>
  );
}
