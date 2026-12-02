import type { HTMLAttributes, ReactElement } from "react";

export type BadgeTone = "neutral" | "accent" | "success" | "warning" | "danger" | "info" | "merge";

export interface BadgeProps extends HTMLAttributes<HTMLSpanElement> {
  tone?: BadgeTone;
  mono?: boolean;
}

const TONE_CLASSES: Record<BadgeTone, string> = {
  neutral: "bg-elevated text-ink-secondary border-border-subtle",
  accent: "bg-accent-soft text-accent border-accent-border",
  success: "bg-success-bg text-success border-success-border",
  warning: "bg-warning-bg text-warning border-warning-border",
  danger: "bg-danger-bg text-danger border-danger-border",
  info: "bg-info-bg text-info border-info-border",
  merge: "bg-merge-bg text-merge border-merge-border",
};

/** Compact pill badge with semantic status tones and optional tabular monospace alignment. */
export function Badge({
  tone = "neutral",
  mono = false,
  className = "",
  children,
  ...rest
}: BadgeProps): ReactElement {
  return (
    <span
      className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 text-xs font-medium leading-tight whitespace-nowrap ${TONE_CLASSES[tone]} ${mono ? "font-mono-tabular" : ""} ${className}`.trim()}
      {...rest}
    >
      {children}
    </span>
  );
}
