import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, test, vi } from "vitest";

import { PanelClient } from "../src/api/client";
import { ReportPanel } from "../src/components/workspace";
import { setLocale } from "../src/i18n";
import {
  attentionCard,
  comparisonReport,
  openQuestion,
  ticketDagDraft,
  ticketDraftItem,
} from "./support/fixtures";
import { MockHub } from "./support/mock_transport";

afterEach(() => {
  localStorage.clear();
  setLocale("en");
  cleanup();
});

describe("ReportPanel (D-BW7 & D-BW6)", () => {
  test("renders sections in exact D-BW7 DOM order with TicketDagEditor collapsed by default", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const report = comparisonReport({
      open_questions: [
        openQuestion({ question_id: "q-1", question: "First?", mandatory: true }),
        openQuestion({ question_id: "q-2", question: "Second?", mandatory: false }),
      ],
    });
    const gate = attentionCard({ card_id: "gate-1", kind: "stage2_spec_gate" });

    render(
      <ReportPanel
        client={client}
        report={report}
        round={1}
        gate={gate}
        onDecided={vi.fn()}
      />,
    );

    const panel = screen.getByTestId("report-panel");
    const order = [
      "open-questions-panel",
      "synthesized-summary-panel",
      "ticket-dag-disclosure",
      "mcp-comparison-disclosure",
      "raw-proposals-disclosure",
      "sticky-decision-bar",
    ];
    const nodes = order.map((id) => screen.getByTestId(id));
    for (let i = 0; i < nodes.length - 1; i += 1) {
      const a = nodes[i];
      const b = nodes[i + 1];
      expect(a).toBeTruthy();
      expect(b).toBeTruthy();
      if (a && b) {
        expect(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
      }
    }
    expect(panel).toBeTruthy();

    // TicketDagEditor is collapsed by default when valid
    const dagDetails = screen.getByTestId("ticket-dag-disclosure");
    expect(dagDetails.hasAttribute("open")).toBe(false);
    expect(screen.getByTestId("ticket-dag-summary").textContent).toContain("2 tickets · 1 dependencies");
  });

  test("auto-opens TicketDagEditor when draft has validation errors", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const badReport = comparisonReport({
      execution_plan: ticketDagDraft({
        tickets: [ticketDraftItem({ ticket_id: "T1", verify_cmds: [] })],
      }),
    });

    render(
      <ReportPanel
        client={client}
        report={badReport}
        round={1}
        gate={null}
        onDecided={vi.fn()}
      />,
    );

    const dagDetails = screen.getByTestId("ticket-dag-disclosure");
    expect(dagDetails.hasAttribute("open")).toBe(true);
    expect(screen.getByTestId("ticket-dag-summary").textContent).toContain("1 errors");
  });

  test("OpenQuestionPicker displays Q1..Qn, mandatory badge, live progress, and focuses unanswered on gate click", async () => {
    const user = userEvent.setup();
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const report = comparisonReport({
      open_questions: [
        openQuestion({
          question_id: "q-1",
          question: "Mandatory choice?",
          mandatory: true,
          options: ["Alpha", "Beta"],
        }),
        openQuestion({
          question_id: "q-2",
          question: "Optional choice?",
          mandatory: false,
          options: ["Gamma", "Delta"],
        }),
      ],
    });
    const gate = attentionCard({ card_id: "gate-1", kind: "stage2_spec_gate" });

    render(
      <ReportPanel
        client={client}
        report={report}
        round={1}
        gate={gate}
        onDecided={vi.fn()}
      />,
    );

    expect(screen.getByTestId("question-number-1").textContent).toBe("Q1");
    expect(screen.getByTestId("question-number-2").textContent).toBe("Q2");
    expect(screen.getByTestId("open-questions-progress").textContent).toBe(
      "Answered 0 / 2 (Mandatory 0 / 1)",
    );

    await user.click(screen.getByTestId("approve-gate"));
    const firstRadio = screen.getByLabelText("Alpha") as HTMLInputElement;
    expect(document.activeElement).toBe(firstRadio);

    await user.click(firstRadio);
    expect(screen.getByTestId("open-questions-progress").textContent).toBe(
      "Answered 1 / 2 (Mandatory 1 / 1)",
    );
  });

  test("readOnly hides sticky decision bar and disables question & DAG editing", () => {
    const client = new PanelClient({ fetch: new MockHub().fetch });
    const report = comparisonReport({
      open_questions: [
        openQuestion({ question_id: "q-1", question: "Pick one?", options: ["A", "B"] }),
      ],
    });

    render(
      <ReportPanel
        client={client}
        report={report}
        round={1}
        gate={null}
        onDecided={vi.fn()}
        readOnly
      />,
    );

    expect(screen.queryByTestId("sticky-decision-bar")).toBeNull();
    expect(screen.queryByTestId("add-ticket-button")).toBeNull();
    expect((screen.getByLabelText("A") as HTMLInputElement).closest("fieldset")).toBeDisabled();
  });
});
