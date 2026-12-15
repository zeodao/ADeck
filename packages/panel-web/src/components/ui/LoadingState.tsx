import { Loader2 } from "lucide-react";
import type { ReactElement } from "react";

import { Card } from "./Card";

export interface LoadingStateProps {
  message: string;
  testId?: string;
}

/** Consistent centered loading card with reduced-motion-safe spinner. */
export function LoadingState({ message, testId }: LoadingStateProps): ReactElement {
  return (
    <Card className="py-8 text-center space-y-2" data-testid={testId}>
      <Loader2
        className="mx-auto size-5 text-accent motion-safe:animate-spin"
        strokeWidth={1.75}
        aria-hidden="true"
      />
      <p className="text-sm text-ink-secondary m-0">{message}</p>
    </Card>
  );
}
