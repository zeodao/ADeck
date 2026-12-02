import type { HTMLAttributes, ReactElement, ReactNode } from "react";

export interface EmptyStateProps extends Omit<HTMLAttributes<HTMLDivElement>, "title"> {
  icon?: ReactNode;
  title?: ReactNode;
  description: ReactNode;
  action?: ReactNode;
}

/** Calm centered empty-state panel for inbox, pipeline, and fleet views. */
export function EmptyState({
  icon,
  title,
  description,
  action,
  className = "",
  ...rest
}: EmptyStateProps): ReactElement {
  return (
    <div
      className={`flex flex-col items-center justify-center rounded-[12px] border border-dashed border-border-strong bg-subtle/60 px-6 py-10 text-center ${className}`.trim()}
      {...rest}
    >
      {icon !== undefined && (
        <div className="mb-3 flex size-10 items-center justify-center rounded-full border border-border-subtle bg-panel text-accent">
          {icon}
        </div>
      )}
      {title !== undefined && <h2 className="text-base font-semibold text-ink">{title}</h2>}
      <p className="mt-1 max-w-md text-sm text-ink-secondary">{description}</p>
      {action !== undefined && <div className="mt-4">{action}</div>}
    </div>
  );
}
