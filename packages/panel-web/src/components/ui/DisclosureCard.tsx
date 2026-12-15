import { ChevronDown } from "lucide-react";
import type { ReactElement, ReactNode } from "react";
import { HeadingTooltip } from "./HeadingTooltip";

export interface DisclosureCardProps {
  /** Short label rendered in `<summary>` (keep plain text/spans — never headings inside `<summary>`). */
  title: ReactNode;
  /** Optional trailing badges or metadata displayed next to the summary label. */
  meta?: ReactNode;
  /** Optional subtitle shown inside the expanded region above `children`. */
  description?: ReactNode;
  /** Whether the `<details>` starts open. Defaults to `false` (collapsed). */
  defaultOpen?: boolean;
  /** Optional `data-testid` on the `<details>` element. */
  testId?: string;
  /** Collapsible body content. */
  children: ReactNode;
}

/**
 * Collapsible surface card backed by native `<details>` / `<summary>` for keyboard and
 * find-in-page accessibility without custom JS state.
 */
export function DisclosureCard({
  title,
  meta,
  description,
  defaultOpen = false,
  testId,
  children,
}: DisclosureCardProps): ReactElement {
  return (
    <details
      open={defaultOpen}
      data-testid={testId}
      className="panel-disclosure @container rounded-md border border-border-subtle bg-panel p-4 shadow-[var(--shadow-card)]"
    >
      <summary className="flex flex-wrap items-center justify-between gap-2 rounded-xs text-sm font-semibold text-ink select-none focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-accent">
        <span className="inline-flex items-center gap-2 min-w-0">
          <ChevronDown
            className="panel-disclosure__chevron size-4 shrink-0 text-ink-muted"
            strokeWidth={1.75}
            aria-hidden="true"
          />
          {description !== undefined ? (
            <HeadingTooltip content={description} focusable={false}>
              <span>{title}</span>
            </HeadingTooltip>
          ) : (
            <span>{title}</span>
          )}
        </span>
        {meta !== undefined && <span className="inline-flex flex-wrap items-center gap-1.5">{meta}</span>}
      </summary>

      <div className="mt-3 pt-3 border-t border-border-subtle space-y-3">
        {children}
      </div>
    </details>
  );
}
