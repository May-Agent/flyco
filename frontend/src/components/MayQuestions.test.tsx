import { fireEvent, render, waitFor } from "@solidjs/testing-library";
import { readFileSync } from "node:fs";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";

const SESSION = "0190e8c6-0000-7000-8000-000000000003";
const OTHER = "0190e8c6-0000-7000-8000-000000000004";

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function mayCalls(): Array<{ body: { action: string } & Record<string, unknown> }> {
  return vi
    .mocked(fetch)
    .mock.calls.filter(([input]) =>
      String(input instanceof Request ? input.url : input).endsWith(
        `/v1/sessions/${SESSION}/may`,
      ),
    )
    .map(([, init]) => ({ body: JSON.parse(String(init?.body ?? "null")) }));
}

function questionsReply() {
  return {
    kind: "questions",
    requests: [
      {
        request: "req-block",
        blocking: true,
        questions: [
          {
            section: "scope",
            question: "which file?",
            options: ["a.rs", "b.rs"],
            multi_select: false,
          },
          {
            section: "vault",
            question: "the token?",
            options: [],
            multi_select: false,
            secret: { name: "TOKEN", scope: "session" },
          },
        ],
      },
      {
        request: "req-open",
        blocking: false,
        questions: [
          {
            section: "",
            question: "todos?",
            options: ["x", "y", "z"],
            multi_select: true,
          },
        ],
      },
    ],
  };
}

async function openForm() {
  const screen = render(() => <MayActions sessionId={SESSION} />);
  const chip = await screen.findByRole("button", { name: "May" });
  fireEvent.click(chip);
  const button = await screen.findByRole("button", { name: /Questions/ });
  fireEvent.click(button);
  return screen;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("MayQuestions", () => {
  it("lists both sets — blocking first — and submits the picked answers", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(ok(questionsReply())),
    );
    const screen = await openForm();

    expect(await screen.findByText("which file?")).toBeTruthy();
    expect(screen.getByText("the token?")).toBeTruthy();
    expect(screen.getByText("todos?")).toBeTruthy();
    expect(screen.getByText("waiting on these answers")).toBeTruthy();
    expect(screen.getByText("TOKEN")).toBeTruthy();
    expect(screen.getByText("session")).toBeTruthy();

    // Wait until the read lands fully — the inputs' disabled flags
    // drop with it, then answer everything.
    const submits = await screen.findAllByRole("button", { name: "Submit answers" });
    expect(submits.length).toBe(2);

    // Pick b.rs, decline the secret, toggle two options in the open set.
    const radios = screen.getAllByRole("radio");
    fireEvent.click(radios[1]!);
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    const boxes = screen.getAllByRole("checkbox");
    fireEvent.click(boxes[0]!);
    fireEvent.click(boxes[2]!);

    // Submit the blocking set.
    await waitFor(() => {
      expect(submits[0]!).toHaveProperty("disabled", false);
    });
    fireEvent.click(submits[0]!);
    await waitFor(() => {
      const answers = mayCalls().filter((call) => call.body.action === "answer_questions");
      expect(answers.length).toBe(1);
      expect(answers[0]!.body.request).toBe("req-block");
      expect(answers[0]!.body.answers).toEqual([
        { kind: "selected", values: ["b.rs"] },
        { kind: "declined" },
      ]);
    });
  });

  it("a typed secret travels masked — the input is a password field", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockResolvedValue(ok(questionsReply())),
    );
    const screen = await openForm();
    await screen.findByText("the token?");

    const submits = await screen.findAllByRole("button", { name: "Submit answers" });
    const secret = screen.getByLabelText("TOKEN secret") as HTMLInputElement;
    expect(secret.type).toBe("password");
    expect(secret.autocomplete).toBe("new-password");
    // Both questions of the blocking set: a pick and the typed secret.
    fireEvent.click(screen.getAllByRole("radio")[0]!);
    fireEvent.input(secret, { target: { value: "sk-live-42" } });

    await waitFor(() => {
      expect(submits[0]!).toHaveProperty("disabled", false);
    });
    fireEvent.click(submits[0]!);
    await waitFor(() => {
      const answers = mayCalls().filter((call) => call.body.action === "answer_questions");
      expect(answers.length).toBe(1);
      expect((answers[0]!.body.answers as unknown[])[1]).toEqual({
        kind: "custom",
        text: "sk-live-42",
      });
      expect((answers[0]!.body.answers as unknown[])[0]).toEqual({
        kind: "selected",
        values: ["a.rs"],
      });
    });
  });

  it("a refusal pins on the view — a manual refresh re-reads", async () => {
    let calls = 0;
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation(() => {
        calls += 1;
        if (calls === 1) {
          return Promise.resolve(ok(questionsReply()));
        }
        if (calls === 2) {
          return Promise.resolve(ok({ kind: "refused", message: "stale" }));
        }
        return Promise.resolve(ok({ kind: "questions", requests: [] }));
      }),
    );
    const screen = await openForm();
    await screen.findByText("which file?");

    // A submit that the room refuses — the notice lands on the view.
    const submits = await screen.findAllByRole("button", { name: "Submit answers" });
    // Fill just enough to submit the open set: pick x.
    const boxes = screen.getAllByRole("checkbox");
    fireEvent.click(boxes[0]!);
    await waitFor(() => {
      expect(submits[1]!).toHaveProperty("disabled", false);
    });
    fireEvent.click(submits[1]!);
    await waitFor(() => {
      expect(screen.getByText("stale")).toBeTruthy();
    });

    // Manual Refresh re-reads and the notice clears.
    const refresh = screen.getByRole("button", { name: "Refresh" });
    await waitFor(() => {
      expect(refresh).toHaveProperty("disabled", false);
    });
    fireEvent.click(refresh);
    await waitFor(() => {
      expect(screen.getByText("no questions are waiting")).toBeTruthy();
    });
    const reads = mayCalls().filter((call) => call.body.action === "questions");
    expect(reads.length).toBe(2);
  });

  it("an answered set drops while the rest stay", async () => {
    let submitted = false;
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation((_input: Request | string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body ?? "{}")) as { action?: string };
        if (body.action === "answer_questions") {
          submitted = true;
          return Promise.resolve(ok({ kind: "answered" }));
        }
        if (body.action === "questions") {
          return Promise.resolve(
            ok(
              submitted
                ? {
                    kind: "questions",
                    requests: [questionsReply().requests[1]],
                  }
                : questionsReply(),
            ),
          );
        }
        return Promise.resolve(ok({ kind: "refused", message: "?" }));
      }),
    );
    const screen = await openForm();
    await screen.findByText("which file?");

    // Answer both questions of the blocking set and submit it.
    const submits = await screen.findAllByRole("button", { name: "Submit answers" });
    const radios = screen.getAllByRole("radio");
    fireEvent.click(radios[0]!);
    fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    await waitFor(() => {
      expect(submits[0]!).toHaveProperty("disabled", false);
    });
    fireEvent.click(submits[0]!);
    await waitFor(() => {
      expect(screen.queryByText("which file?")).toBeNull();
    });
    expect(screen.getByText("todos?")).toBeTruthy();
  });
});

describe("MayQuestions — refresh semantics", () => {
  it("a reorder keeps the draft on its set; a resolved set drops its card", async () => {
    let swapped = false;
    let emptied = false;
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation((_input: Request | string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body ?? "{}")) as { action?: string };
        if (body.action === "questions") {
          const requests = emptied
            ? [questionsReply().requests[1]]
            : swapped
              ? [...questionsReply().requests].reverse()
              : questionsReply().requests;
          return Promise.resolve(ok({ kind: "questions", requests }));
        }
        return Promise.resolve(ok({ kind: "refused", message: "?" }));
      }),
    );
    const screen = await openForm();
    await screen.findByText("which file?");

    // Draft an answer in the OPEN set — pick x.
    const submits = await screen.findAllByRole("button", { name: "Submit answers" });
    fireEvent.click(screen.getAllByRole("checkbox")[0]!);

    // The reply reorders the list — the draft stays on req-open.
    swapped = true;
    const refresh = screen.getByRole("button", { name: "Refresh" });
    await waitFor(() => {
      expect(refresh).toHaveProperty("disabled", false);
    });
    fireEvent.click(refresh);
    // After the reorder the open set comes first — the draft's checkbox
    // is still checked on it.
    await waitFor(() => {
      expect(screen.getAllByRole("button", { name: "Submit answers" }).length).toBe(2);
    });
    const firstCard = document.querySelector("section");
    expect(firstCard?.textContent).toContain("todos?");
    expect(
      (firstCard?.querySelector('input[type="checkbox"]') as HTMLInputElement | null)
        ?.checked,
    ).toBe(true);
    void submits;

    // The blocking set resolves — its card drops, the draft stays.
    emptied = true;
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await waitFor(() => {
      expect(screen.queryByText("which file?")).toBeNull();
    });
    expect(screen.getByText("todos?")).toBeTruthy();
    expect((screen.getAllByRole("checkbox")[0] as HTMLInputElement).checked).toBe(true);
  });
});

describe("MayQuestions — repo trust fixture", () => {
  // The fixture shared with the TUI: same request, same "repo-trust"
  // section and the same chosen option on both clients.
  const fixture = JSON.parse(
    readFileSync("../daemon/src/harness/may/testdata/repo_trust.json", "utf-8"),
  ) as { requests: { request: string; questions: { options: string[] }[] }[] };

  it("selects the same pinned option the TUI picks", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation((_input: Request | string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body ?? "{}")) as { action?: string };
        if (body.action === "questions") {
          return Promise.resolve(ok(fixture));
        }
        return Promise.resolve(ok({ kind: "answered" }));
      }),
    );
    const screen = await openForm();

    const trustQuestion = fixture.requests[0]!.questions[0]!;
    expect(
      await screen.findByText(
        "May can open pull requests on github.com/lexoliu/flyco. How should it work with this repository?",
      ),
    ).toBeTruthy();
    expect(screen.getByText("repo-trust")).toBeTruthy();

    // The second option — `prs-only` — same as the TUI.
    fireEvent.click(screen.getAllByRole("radio")[1]!);

    const submit = await screen.findByRole("button", { name: "Submit answers" });
    await waitFor(() => {
      expect(submit).toHaveProperty("disabled", false);
    });
    fireEvent.click(submit);

    await waitFor(() => {
      const answers = mayCalls().filter((call) => call.body.action === "answer_questions");
      expect(answers.length).toBe(1);
      expect(answers[0]!.body.request).toBe(fixture.requests[0]!.request);
      expect(answers[0]!.body.answers).toEqual([
        { kind: "selected", values: [trustQuestion.options[1]] },
      ]);
    });
  });

  it("a withdrawn set drops the drafted pick — refresh sends nothing stale", async () => {
    let withdrawn = false;
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation((_input: Request | string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body ?? "{}")) as { action?: string };
        if (body.action === "questions") {
          return Promise.resolve(
            ok(withdrawn ? { kind: "questions", requests: [] } : fixture),
          );
        }
        return Promise.resolve(ok({ kind: "answered" }));
      }),
    );
    const screen = await openForm();

    // Pick an option but do not submit yet.
    await screen.findByText("repo-trust");
    fireEvent.click(screen.getAllByRole("radio")[1]!);

    // The wait is withdrawn — the refresh lists nothing.
    withdrawn = true;
    fireEvent.click(await screen.findByRole("button", { name: "Refresh" }));
    await waitFor(() => {
      expect(screen.queryByText("repo-trust")).not.toBeInTheDocument();
    });

    const sends = mayCalls().filter((call) => call.body.action === "answer_questions");
    expect(sends.length).toBe(0);
  });
});

describe("MayQuestions — dismissal", () => {
  it("a typed secret dies with the view — a session switch submits nothing and reopens blank", async () => {
    vi.stubGlobal(
      "fetch",
      vi.fn().mockImplementation((_input: Request | string, init?: RequestInit) => {
        const body = JSON.parse(String(init?.body ?? "{}")) as { action?: string };
        if (body.action === "questions") {
          return Promise.resolve(ok(questionsReply()));
        }
        return Promise.resolve(ok({ kind: "refused", message: "?" }));
      }),
    );
    const [sessionId, setSessionId] = createSignal(SESSION);
    const screen = render(() => <MayActions sessionId={sessionId()} />);
    const chip = await screen.findByRole("button", { name: "May" });
    fireEvent.click(chip);
    fireEvent.click(await screen.findByRole("button", { name: /Questions/ }));
    await screen.findByText("the token?");

    // Type a secret — then leave: Esc out of the view, and a session
    // switch on top of it.
    const secret = screen.getByLabelText("TOKEN secret") as HTMLInputElement;
    fireEvent.input(secret, { target: { value: "sk-held" } });
    fireEvent.keyDown(document.body, { key: "Escape" });
    setSessionId(OTHER);

    // Nothing was submitted — and a reopen reads blank.
    const sends = mayCalls().filter((call) => call.body.action === "answer_questions");
    expect(sends.length).toBe(0);

    setSessionId(SESSION);
    fireEvent.click(await screen.findByRole("button", { name: "May" }));
    fireEvent.click(await screen.findByRole("button", { name: /Questions/ }));
    const field = (await screen.findByLabelText("TOKEN secret")) as HTMLInputElement;
    expect(field.value).toBe("");
  });
});
