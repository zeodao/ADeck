import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { HeadingTooltip } from "../src/components/ui";

describe("HeadingTooltip", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("wires aria-describedby and opens after 200ms hover delay", () => {
    render(
      <HeadingTooltip content="Detailed explanation">
        <h1>Attention Inbox</h1>
      </HeadingTooltip>,
    );

    const heading = screen.getByRole("heading", { name: "Attention Inbox" });
    const trigger = heading.parentElement!;
    const tooltip = screen.getByRole("tooltip", { hidden: true });

    expect(trigger).toHaveAttribute("aria-describedby", tooltip.id);
    expect(trigger).toHaveAttribute("tabindex", "0");
    expect(tooltip).toHaveAttribute("hidden");

    fireEvent.mouseEnter(trigger);
    act(() => {
      vi.advanceTimersByTime(199);
    });
    expect(tooltip).toHaveAttribute("hidden");

    act(() => {
      vi.advanceTimersByTime(1);
    });
    expect(tooltip).not.toHaveAttribute("hidden");
  });

  it("stays open when pointer moves onto the tooltip and closes after leaving both", () => {
    render(
      <HeadingTooltip content="Hoverable tooltip">
        <h1>Fleet Monitor</h1>
      </HeadingTooltip>,
    );

    const trigger = screen.getByRole("heading", { name: "Fleet Monitor" }).parentElement!;
    const tooltip = screen.getByRole("tooltip", { hidden: true });

    fireEvent.mouseEnter(trigger);
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(tooltip).not.toHaveAttribute("hidden");

    fireEvent.mouseLeave(trigger);
    fireEvent.mouseEnter(tooltip);
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(tooltip).not.toHaveAttribute("hidden");

    fireEvent.mouseLeave(tooltip);
    act(() => {
      vi.advanceTimersByTime(120);
    });
    expect(tooltip).toHaveAttribute("hidden");
  });

  it("opens immediately on focus and dismisses on Escape without moving focus", () => {
    render(
      <HeadingTooltip content="Keyboard accessible">
        <h1>Tokens</h1>
      </HeadingTooltip>,
    );

    const trigger = screen.getByRole("heading", { name: "Tokens" }).parentElement!;
    const tooltip = screen.getByRole("tooltip", { hidden: true });

    act(() => {
      trigger.focus();
    });
    expect(tooltip).not.toHaveAttribute("hidden");
    expect(document.activeElement).toBe(trigger);

    fireEvent.keyDown(document, { key: "Escape" });
    expect(tooltip).toHaveAttribute("hidden");
    expect(document.activeElement).toBe(trigger);
  });

  it("omits tabIndex when focusable is false", () => {
    render(
      <HeadingTooltip content="Inside label" focusable={false}>
        <span>Fast-Track Mode</span>
      </HeadingTooltip>,
    );

    const trigger = screen.getByText("Fast-Track Mode").parentElement!;
    expect(trigger).not.toHaveAttribute("tabindex");
  });
});
