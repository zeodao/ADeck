import type { ComponentPropsWithRef, ReactElement } from "react";

export type ButtonVariant = "primary" | "secondary" | "danger" | "ghost";
export type ButtonSize = "sm" | "md";

export interface ButtonProps extends ComponentPropsWithRef<"button"> {
  variant?: ButtonVariant;
  size?: ButtonSize;
}

const VARIANT_CLASSES: Record<ButtonVariant, string> = {
  primary:
    "btn-primary text-accent-fg border-transparent font-semibold disabled:bg-none disabled:bg-elevated disabled:text-ink-muted disabled:border-border-strong disabled:shadow-none",
  secondary:
    "bg-elevated text-ink border-border-strong shadow-xs hover:bg-subtle hover:border-border-strong",
  danger:
    "bg-danger-bg text-danger border-danger-border hover:bg-danger hover:text-white font-semibold",
  ghost:
    "bg-transparent text-ink-secondary border-transparent hover:bg-elevated hover:text-ink",
};

const SIZE_CLASSES: Record<ButtonSize, string> = {
  sm: "px-2.5 py-1.5 text-xs rounded-sm gap-1.5 min-h-[32px]",
  md: "px-3.5 py-2 text-sm rounded-sm gap-2 min-h-[36px]",
};

/** Precision Mission Control button primitive with accessible focus and disabled states. */
export function Button({
  variant = "secondary",
  size = "md",
  className = "",
  type = "button",
  ref,
  children,
  ...rest
}: ButtonProps): ReactElement {
  return (
    <button
      ref={ref}
      type={type}
      className={`inline-flex items-center justify-center border font-medium transition-colors duration-150 cursor-pointer disabled:opacity-50 disabled:cursor-not-allowed ${VARIANT_CLASSES[variant]} ${SIZE_CLASSES[size]} ${className}`.trim()}
      {...rest}
    >
      {children}
    </button>
  );
}
