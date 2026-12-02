import { AlertCircle, AlertTriangle, CheckCircle2, Info } from "lucide-react";
import type { HTMLAttributes, ReactElement, ReactNode } from "react";

export type AlertTone = "danger" | "warning" | "info" | "success";

export interface AlertBannerProps extends Omit<HTMLAttributes<HTMLDivElement>, "title"> {
  tone?: AlertTone;
  title?: ReactNode;
  liveRole?: "alert" | "status";
}

const TONE_CLASSES: Record<AlertTone, string> = {
  danger: "bg-danger-bg text-danger border-danger-border border-l-4 border-l-danger",
  warning: "bg-warning-bg text-warning border-warning-border border-l-4 border-l-warning",
  info: "bg-info-bg text-info border-info-border border-l-4 border-l-info",
  success: "bg-success-bg text-success border-success-border border-l-4 border-l-success",
};

const TONE_ICONS: Record<AlertTone, typeof AlertCircle> = {
  danger: AlertCircle,
  warning: AlertTriangle,
  info: Info,
  success: CheckCircle2,
};

/** Accessible status/error banner pairing color with a semantic icon (WCAG 1.4.1). */
export function AlertBanner({
  tone = "info",
  title,
  liveRole,
  className = "",
  children,
  ...rest
}: AlertBannerProps): ReactElement {
  const Icon = TONE_ICONS[tone];
  const resolvedRole = liveRole ?? (tone === "danger" || tone === "warning" ? "alert" : "status");
  return (
    <div
      role={resolvedRole}
      aria-live={resolvedRole === "status" ? "polite" : undefined}
      className={`flex items-start gap-3 rounded-[10px] border p-3.5 text-sm ${TONE_CLASSES[tone]} ${className}`.trim()}
      {...rest}
    >
      <Icon className="mt-0.5 size-4 shrink-0" strokeWidth={1.75} aria-hidden="true" />
      <div className="min-w-0 flex-1 space-y-1">
        {title !== undefined && <div className="font-semibold text-ink">{title}</div>}
        <div className="text-ink-secondary">{children}</div>
      </div>
    </div>
  );
}
