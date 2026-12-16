import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import {
  ExpandableMarkdown,
  MarkdownContent,
  UnifiedDiffView,
} from "../src/components/markdown";
import { setLocale } from "../src/i18n";

describe("markdown components", () => {
  beforeEach(() => {
    setLocale("en");
  });

  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  test("renders GFM headings, lists, tables, blockquotes, inline code, and code blocks with copy", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    const md = [
      "# Heading 1",
      "",
      "> Quoted guidance",
      "",
      "- Item A",
      "  - Nested B",
      "",
      "Inline `foo()` code.",
      "",
      "| Col A | Col B |",
      "| --- | --- |",
      "| 1 | 2 |",
      "",
      "```ts",
      "const x = 42;",
      "```",
    ].join("\n");

    const { container } = render(<MarkdownContent content={md} testId="md-root" />);
    const root = screen.getByTestId("md-root");

    expect(root.querySelector("h1")).toHaveTextContent("Heading 1");
    expect(root.querySelector("blockquote")).toHaveTextContent("Quoted guidance");
    expect(root.querySelector("table")).toBeInTheDocument();
    expect(root.querySelector("code")).toHaveTextContent("foo()");
    expect(root.querySelector(".panel-md-codeblock__lang")).toHaveTextContent("ts");

    const copyBtn = screen.getByRole("button", { name: "Copy code" });
    fireEvent.click(copyBtn);

    expect(writeText).toHaveBeenCalledWith("const x = 42;");
    expect(await screen.findByRole("button", { name: "Copied" })).toBeInTheDocument();
    expect(container.querySelector(".panel-md-table-wrap")).toHaveAttribute("tabindex", "0");
  });

  test("blocks XSS: escapes raw HTML and strips unsafe link protocols", () => {
    const md = [
      '<script>alert("xss")</script>',
      '<img src="x" onerror="alert(1)" />',
      "",
      "[evil](javascript:alert(1))",
      "[data](data:text/html,<script>alert(1)</script>)",
      "[safe](https://example.com/docs)",
      "[anchor](#section-1)",
    ].join("\n");

    const { container } = render(<MarkdownContent content={md} />);

    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("img")).toBeNull();

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(2);
    expect(links[0]).toHaveAttribute("href", "https://example.com/docs");
    expect(links[0]).toHaveAttribute("target", "_blank");
    expect(links[0]).toHaveAttribute("rel", "noopener noreferrer");
    expect(links[1]).toHaveAttribute("href", "#section-1");
    expect(links[1]).not.toHaveAttribute("target");
  });

  test("ExpandableMarkdown toggles long content and omits toggle for short content", () => {
    const shortMd = "Short summary.";
    const { rerender } = render(
      <ExpandableMarkdown content={shortMd} testId="exp-short" />,
    );
    expect(screen.queryByTestId("exp-short-toggle")).toBeNull();

    const longMd = Array.from({ length: 12 }, (_, i) => `- Line ${i + 1}`).join("\n");
    rerender(<ExpandableMarkdown content={longMd} testId="exp-long" />);

    const toggle = screen.getByTestId("exp-long-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveTextContent("Show more");

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toHaveTextContent("Show less");
  });

  test("UnifiedDiffView classifies file headers, hunks, additions, deletions, and context", () => {
    const diff = [
      "diff --git a/GLOSSARY.md b/GLOSSARY.md",
      "--- a/GLOSSARY.md",
      "+++ b/GLOSSARY.md",
      "@@ -1,3 +1,3 @@",
      " unchanged",
      "-old line",
      "+new line",
    ].join("\n");

    const { container } = render(<UnifiedDiffView diff={diff} testId="diff-view" />);
    const view = screen.getByTestId("diff-view");

    expect(view).toHaveTextContent("+1 additions");
    expect(view).toHaveTextContent("-1 deletions");
    expect(container.querySelectorAll('[data-diff-kind="file"]')).toHaveLength(3);
    expect(container.querySelectorAll('[data-diff-kind="hunk"]')).toHaveLength(1);
    expect(container.querySelectorAll('[data-diff-kind="add"]')).toHaveLength(1);
    expect(container.querySelectorAll('[data-diff-kind="del"]')).toHaveLength(1);
    expect(container.querySelectorAll('[data-diff-kind="ctx"]')).toHaveLength(1);

    const { container: emptyContainer } = render(<UnifiedDiffView diff="   " testId="empty-diff" />);
    expect(emptyContainer).toHaveTextContent("No diff");
  });
});
