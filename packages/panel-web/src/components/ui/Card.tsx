import type { HTMLAttributes, ReactElement } from "react";

export type CardSurface = "panel" | "elevated" | "subtle";

export interface CardProps extends HTMLAttributes<HTMLDivElement> {
  surface?: CardSurface;
  /** Enables CSS Container Queries (`@container`) on the card boundary. */
  container?: boolean;
}

const SURFACE_CLASSES: Record<CardSurface, string> = {
  panel: "bg-panel border-border-subtle shadow-[var(--shadow-card)]",
  elevated: "bg-elevated border-border-strong shadow-[var(--shadow-card)]",
  subtle: "bg-subtle border-border-subtle",
};

/** Surface card with 1px precision border and optional CSS Container Query host. */
export function Card({
  surface = "panel",
  container = true,
  className = "",
  children,
  ...rest
}: CardProps): ReactElement {
  return (
    <div
      className={`rounded-[10px] border p-4 ${container ? "@container" : ""} ${SURFACE_CLASSES[surface]} ${className}`.trim()}
      {...rest}
    >
      {children}
    </div>
  );
}
