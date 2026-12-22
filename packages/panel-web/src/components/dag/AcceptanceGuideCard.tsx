import { ExternalLink } from "lucide-react";
import {
  Children,
  cloneElement,
  createContext,
  isValidElement,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ComponentPropsWithoutRef,
  type ReactElement,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import type { Components } from "react-markdown";
import type { ExtraProps } from "react-markdown";

import { ExpandableMarkdown } from "../markdown";
import { Badge, DisclosureCard } from "../ui";

export interface AcceptanceGuideCardProps {
  content: string;
  briefId: string;
  headKey: string;
  defaultOpen: boolean;
  testId: string;
  acceptLink?: (() => void) | undefined;
}

interface ParsedTaskItem {
  index: number;
  line: number;
  defaultChecked: boolean;
  label: string;
}

const FENCE_RE = /^[ \t]*(`{3,}|~{3,})/;
const TASK_ITEM_RE = /^[ \t]*(?:[-*+]|\d+[.)])[ \t]+\[([ xX])\](?:[ \t]+(.*))?$/;

function storageKeyFor(briefId: string, headKey: string): string {
  return `panel-acceptance-guide:${briefId}:${headKey}`;
}

function parseTaskItems(content: string): ParsedTaskItem[] {
  const lines = content.split(/\r?\n/);
  const items: ParsedTaskItem[] = [];
  let inFence = false;
  let fenceChar = "";
  let fenceLen = 0;

  for (let i = 0; i < lines.length; i += 1) {
    const lineText = lines[i] ?? "";
    const fenceMatch = FENCE_RE.exec(lineText);
    if (fenceMatch !== null) {
      const marker = fenceMatch[1] ?? "";
      const ch = marker[0] ?? "";
      if (!inFence) {
        inFence = true;
        fenceChar = ch;
        fenceLen = marker.length;
      } else if (ch === fenceChar && marker.length >= fenceLen && lineText.trim() === marker) {
        inFence = false;
        fenceChar = "";
        fenceLen = 0;
      }
      continue;
    }
    if (inFence) continue;

    const match = TASK_ITEM_RE.exec(lineText);
    if (match === null) continue;
    const mark = match[1] ?? " ";
    const rawLabel = (match[2] ?? "").trim();
    const index = items.length;
    items.push({
      index,
      line: i + 1,
      defaultChecked: mark.toLowerCase() === "x",
      label: rawLabel || `Checklist item ${index + 1}`,
    });
  }

  return items;
}

function initialCheckedSet(
  storageKey: string,
  items: readonly ParsedTaskItem[],
): Set<number> {
  const fallback = new Set<number>(
    items.filter((item) => item.defaultChecked).map((item) => item.index),
  );
  try {
    const raw = globalThis.localStorage?.getItem(storageKey);
    if (raw === null || raw === undefined) return fallback;
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return fallback;
    const valid = new Set<number>();
    const total = items.length;
    for (const entry of parsed) {
      if (typeof entry === "number" && Number.isInteger(entry) && entry >= 0 && entry < total) {
        valid.add(entry);
      }
    }
    return valid;
  } catch {
    return fallback;
  }
}

function persistCheckedSet(storageKey: string, checked: ReadonlySet<number>): void {
  try {
    const sorted = Array.from(checked).sort((a, b) => a - b);
    globalThis.localStorage?.setItem(storageKey, JSON.stringify(sorted));
  } catch {
    // Graceful in-memory fallback when localStorage is unavailable or throws.
  }
}

interface TaskListContextValue {
  taskItemByLine: ReadonlyMap<number, ParsedTaskItem>;
  checkedIndices: ReadonlySet<number>;
  testId: string;
  toggleItem: (index: number) => void;
}

const TaskListContext = createContext<TaskListContextValue | null>(null);

function replaceLeadingCheckbox(
  nodes: ReactNode,
  item: ParsedTaskItem,
  ctx: TaskListContextValue,
): { children: ReactNode; replaced: boolean } {
  let replaced = false;
  const mapped = Children.map(nodes, (child) => {
    if (replaced || !isValidElement<{ type?: string; children?: ReactNode }>(child)) {
      return child;
    }
    if (child.type === "input" && child.props.type === "checkbox") {
      replaced = true;
      return (
        <input
          type="checkbox"
          className="panel-acceptance-guide__checkbox"
          checked={ctx.checkedIndices.has(item.index)}
          aria-label={item.label}
          data-testid={`${ctx.testId}-checkbox-${item.index}`}
          onChange={() => ctx.toggleItem(item.index)}
        />
      );
    }
    if (child.type === "p" && child.props.children !== undefined) {
      const inner = replaceLeadingCheckbox(child.props.children, item, ctx);
      if (inner.replaced) {
        replaced = true;
        return cloneElement(child, undefined, inner.children);
      }
    }
    return child;
  });
  return { children: mapped, replaced };
}

function TaskListItem({
  className,
  node,
  children,
  ...rest
}: ComponentPropsWithoutRef<"li"> & ExtraProps): ReactElement {
  const ctx = useContext(TaskListContext);
  const line = node?.position?.start.line;
  const item = ctx !== null && line !== undefined ? ctx.taskItemByLine.get(line) : undefined;
  if (ctx === null || item === undefined) {
    return (
      <li className={className} {...rest}>
        {children}
      </li>
    );
  }
  const { children: updatedChildren } = replaceLeadingCheckbox(children, item, ctx);
  return (
    <li className={className} {...rest}>
      {updatedChildren}
    </li>
  );
}

const TASK_LIST_COMPONENTS: Components = {
  li: TaskListItem,
};

/**
 * Renders `.scratch/<brief_id>/acceptance-guide.md` inside a `DisclosureCard` +
 * `ExpandableMarkdown` (no nested scroll container), with client-side interactive
 * GFM task-list checkboxes persisted per `briefId + headKey`.
 */
export function AcceptanceGuideCard({
  content,
  briefId,
  headKey,
  defaultOpen,
  testId,
  acceptLink,
}: AcceptanceGuideCardProps): ReactElement {
  const { t } = useTranslation();
  const storageKey = storageKeyFor(briefId, headKey);
  const taskItems = useMemo(() => parseTaskItems(content), [content]);
  const taskItemByLine = useMemo(() => {
    const map = new Map<number, ParsedTaskItem>();
    for (const item of taskItems) {
      map.set(item.line, item);
    }
    return map;
  }, [taskItems]);

  const [checkedIndices, setCheckedIndices] = useState<Set<number>>(() =>
    initialCheckedSet(storageKey, taskItems),
  );

  useEffect(() => {
    setCheckedIndices(initialCheckedSet(storageKey, taskItems));
  }, [storageKey, taskItems]);

  const totalCount = taskItems.length;
  const doneCount = useMemo(() => {
    let count = 0;
    for (const item of taskItems) {
      if (checkedIndices.has(item.index)) count += 1;
    }
    return count;
  }, [checkedIndices, taskItems]);

  const toggleItem = (index: number): void => {
    const next = new Set(checkedIndices);
    if (next.has(index)) {
      next.delete(index);
    } else {
      next.add(index);
    }
    setCheckedIndices(next);
    persistCheckedSet(storageKey, next);
  };

  const taskListContextValue = useMemo<TaskListContextValue>(
    () => ({
      taskItemByLine,
      checkedIndices,
      testId,
      toggleItem,
    }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [taskItemByLine, checkedIndices, storageKey, testId],
  );

  const meta =
    totalCount > 0 || acceptLink !== undefined ? (
      <>
        {totalCount > 0 && (
          <Badge
            tone={doneCount === totalCount ? "success" : "neutral"}
            mono
            data-testid={`${testId}-progress`}
          >
            {t("dag.acceptanceGuide.progress", { done: doneCount, total: totalCount })}
          </Badge>
        )}
        {acceptLink !== undefined && (
          <button
            type="button"
            data-testid={`${testId}-open-accept`}
            onClick={(event) => {
              event.preventDefault();
              event.stopPropagation();
              acceptLink();
            }}
            className="inline-flex items-center gap-1 rounded-xs border border-border-subtle bg-elevated px-2 py-0.5 text-xs font-medium text-accent hover:bg-subtle hover:underline cursor-pointer"
          >
            <span>{t("dag.acceptanceGuide.openAcceptTab")}</span>
            <ExternalLink className="size-3" strokeWidth={1.75} aria-hidden="true" />
          </button>
        )}
      </>
    ) : undefined;

  return (
    <DisclosureCard
      title={t("dag.acceptanceGuide.title")}
      meta={meta}
      defaultOpen={defaultOpen}
      testId={testId}
    >
      <TaskListContext.Provider value={taskListContextValue}>
        <ExpandableMarkdown
          content={content}
          maxCollapsedHeightPx={320}
          compact
          markdownClassName="panel-acceptance-guide"
          testId={`${testId}-markdown`}
          components={TASK_LIST_COMPONENTS}
        />
      </TaskListContext.Provider>
    </DisclosureCard>
  );
}
