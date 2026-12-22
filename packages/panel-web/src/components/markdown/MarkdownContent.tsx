import { Check, Copy } from "lucide-react";
import {
  Children,
  isValidElement,
  useEffect,
  useRef,
  useState,
  type ReactElement,
  type ReactNode,
} from "react";
import { useTranslation } from "react-i18next";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";

export interface MarkdownContentProps {
  content: string;
  className?: string;
  compact?: boolean;
  constrainMeasure?: boolean;
  testId?: string;
  components?: Components;
}

function isSafeHref(href: string | undefined): boolean {
  if (!href) return false;
  const trimmed = href.trim();
  if (trimmed.startsWith("#")) return true;
  try {
    const parsed = new URL(trimmed, "https://panel.invalid");
    // Disallow relative paths resolved against panel.invalid unless original started with http/https/mailto
    if (!/^(https?:|mailto:)/i.test(trimmed)) {
      return false;
    }
    return parsed.protocol === "http:" || parsed.protocol === "https:" || parsed.protocol === "mailto:";
  } catch {
    return false;
  }
}

function safeUrlTransform(url: string): string {
  return isSafeHref(url) ? url : "";
}

function extractTextContent(node: ReactNode): string {
  if (typeof node === "string" || typeof node === "number") {
    return String(node);
  }
  if (Array.isArray(node)) {
    return node.map(extractTextContent).join("");
  }
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return extractTextContent(node.props.children);
  }
  return "";
}

function CodeBlock({ children }: { children: ReactNode }): ReactElement {
  const { t } = useTranslation();
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
      }
    };
  }, []);

  let language = "text";
  const childArray = Children.toArray(children);
  const firstChild = childArray[0];
  if (isValidElement<{ className?: string }>(firstChild) && firstChild.props.className) {
    const langMatch = firstChild.props.className.match(/language-([A-Za-z0-9_+-]+)/);
    if (langMatch?.[1]) {
      language = langMatch[1];
    }
  }

  const rawText = extractTextContent(children).replace(/\n$/, "");

  const handleCopy = async () => {
    try {
      if (navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(rawText);
      }
      setCopied(true);
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
      }
      timerRef.current = setTimeout(() => {
        setCopied(false);
      }, 2000);
    } catch {
      setCopied(false);
    }
  };

  return (
    <div className="panel-md-codeblock">
      <div className="panel-md-codeblock__header">
        <span className="panel-md-codeblock__lang">{language}</span>
        <span className="panel-md-codeblock__copy-wrap">
          <button
            type="button"
            className="panel-md-codeblock__copy-btn"
            data-copied={copied ? "true" : undefined}
            aria-label={copied ? t("markdown.copiedCode") : t("markdown.copyCode")}
            onClick={() => void handleCopy()}
          >
            {copied ? (
              <Check className="size-3.5" aria-hidden="true" />
            ) : (
              <Copy className="size-3.5" aria-hidden="true" />
            )}
            <span>{copied ? t("markdown.copiedCode") : t("markdown.copyCode")}</span>
          </button>
          <span className="panel-md-codeblock__status sr-only" role="status">
            {copied ? t("markdown.copiedCode") : ""}
          </span>
        </span>
      </div>
      <pre>{children}</pre>
    </div>
  );
}

const markdownComponents: Components = {
  a({ href, children }) {
    if (!isSafeHref(href)) {
      return <span>{children}</span>;
    }
    const isAnchor = href?.trim().startsWith("#");
    return (
      <a
        href={href}
        target={isAnchor ? undefined : "_blank"}
        rel={isAnchor ? undefined : "noopener noreferrer"}
      >
        {children}
      </a>
    );
  },
  pre({ children }) {
    return <CodeBlock>{children}</CodeBlock>;
  },
  table({ children }) {
    return (
      <div tabIndex={0} role="region" aria-label="Markdown table" className="panel-md-table-wrap">
        <table>{children}</table>
      </div>
    );
  },
};

/**
 * Renders GFM Markdown safely without `rehype-raw` (all raw HTML is escaped).
 */
export function MarkdownContent({
  content,
  className = "",
  compact = false,
  constrainMeasure = true,
  testId,
  components,
}: MarkdownContentProps): ReactElement {
  const classes = [
    "panel-md",
    compact ? "panel-md--compact" : "",
    constrainMeasure ? "panel-md--measure" : "",
    className,
  ]
    .filter(Boolean)
    .join(" ");

  const mergedComponents: Components =
    components === undefined ? markdownComponents : { ...markdownComponents, ...components };

  return (
    <div data-testid={testId} className={classes}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        urlTransform={safeUrlTransform}
        components={mergedComponents}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
}
