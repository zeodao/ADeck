import { useEffect, useRef, useState, type ReactElement } from "react";
import { useTranslation } from "react-i18next";
import type { Components } from "react-markdown";
import { MarkdownContent } from "./MarkdownContent";

export interface ExpandableMarkdownProps {
  content: string;
  maxCollapsedHeightPx?: number;
  compact?: boolean;
  className?: string;
  markdownClassName?: string;
  testId?: string;
  components?: Components;
}

function fallbackNeedsExpand(content: string, maxCollapsedHeightPx: number): boolean {
  const approxLines = Math.max(4, Math.floor(maxCollapsedHeightPx / 30));
  const approxChars = Math.max(180, approxLines * 48);
  return content.split(/\r?\n/).length > approxLines || content.length > approxChars;
}

/**
 * Renders Markdown inside a height-capped container with a bottom fade mask and
 * accessible Expand / Collapse toggle when content overflows.
 */
export function ExpandableMarkdown({
  content,
  maxCollapsedHeightPx = 192,
  compact = false,
  className = "",
  markdownClassName,
  testId,
  components,
}: ExpandableMarkdownProps): ReactElement {
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const [overflows, setOverflows] = useState(() =>
    fallbackNeedsExpand(content, maxCollapsedHeightPx),
  );
  const bodyRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const el = bodyRef.current;
    if (!el) return;

    const measure = () => {
      if (el.clientHeight === 0 && el.scrollHeight === 0) {
        // jsdom / non-layout environment fallback
        setOverflows(fallbackNeedsExpand(content, maxCollapsedHeightPx));
        return;
      }
      setOverflows(el.scrollHeight > maxCollapsedHeightPx + 8);
    };

    measure();

    if (typeof ResizeObserver === "undefined") {
      return;
    }

    const observer = new ResizeObserver(() => {
      measure();
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, [content, maxCollapsedHeightPx]);

  const isCollapsed = overflows && !expanded;

  return (
    <div className={`space-y-1.5 ${className}`.trim()}>
      <div
        ref={bodyRef}
        data-testid={testId}
        style={isCollapsed ? { maxBlockSize: `${maxCollapsedHeightPx}px` } : undefined}
        className={isCollapsed ? "panel-md-expandable__body--collapsed" : undefined}
      >
        <MarkdownContent
          content={content}
          compact={compact}
          {...(markdownClassName !== undefined ? { className: markdownClassName } : {})}
          {...(components !== undefined ? { components } : {})}
        />
        {isCollapsed && <div className="panel-md-expandable__fade" aria-hidden="true" />}
      </div>
      {overflows && (
        <button
          type="button"
          data-testid={testId ? `${testId}-toggle` : undefined}
          aria-expanded={expanded}
          onClick={() => setExpanded((current) => !current)}
          className="border-0 bg-transparent p-0 text-xs font-medium text-accent hover:underline cursor-pointer"
        >
          {expanded ? t("markdown.collapseContent") : t("markdown.expandContent")}
        </button>
      )}
    </div>
  );
}
