import type { HTMLAttributes, ReactElement } from "react";

export type StatusDotTone = "success" | "warning" | "danger" | "info" | "merge" | "neutral";

export interface StatusDotProps extends HTMLAttributes<HTMLSpanElement> {
  tone?: StatusDotTone;
  pulse?: boolean;
}

const DOT_COLORS: Record<StatusDotTone, string> = {
  success: "bg-success",
  warning: "bg-warning",
  danger: "bg-danger",
  info: "bg-info",
  merge: "bg-merge",
  neutral: "bg-ink-muted",
};

/** Semantic liveness dot that respects `prefers-reduced-motion` when pulsing. */
export function StatusDot({
  tone = "neutral",
  pulse = false,
  className = "",
  ...rest
}: StatusDotProps): ReactElement {
  return (
    <span
      aria-hidden="true"
      className={`relative inline-flex size-2 shrink-0 items-center justify-center ${className}`.trim()}
      {...rest}
    >
      {pulse && (
        <span
          className={`absolute inline-flex size-full rounded-full opacity-75 motion-safe:animate-ping ${DOT_COLORS[tone]}`}
        />
      )}
      <span className={`relative inline-flex size-2 rounded-full ${DOT_COLORS[tone]}`} />
    </span>
  );
}
