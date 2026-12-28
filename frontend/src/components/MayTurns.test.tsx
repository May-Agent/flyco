/** The turns panel — queue list, draft send, removal confirm, history
 * paging — against the same fake `mayAction` seam the other May views
 * use. */
import { cleanup, fireEvent, render, waitFor } from "@solidjs/testing-library";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayTurns from "./MayTurns";

vi.mock("../api/client", async (importOriginal) => {
  const original = await importOriginal<typeof import("../api/client")>();
  return {
    ...original,
    mayAction: vi.fn(async () => ({ kind: "queue", entries: [] })),
    listSessionFiles: vi.fn(async () => ({
      path: "",
      truncated: false,
      entries: [
        { name: "src", path: "src", kind: "directory", ignored: false },
        { name: "notes.txt", path: "notes.txt", kind: "file", ignored: false },
      ],
    })),
  };
});

const ENTRY = {
  target: "aa".repeat(32),
  mode: "queue" as const,
  content: "later 中文 日本語 한국어",
  attachments: ["plan.md"],
  state: "pending" as const,
  created_at: "2026-03-08T12:00:00Z",
};

function base(over: Partial<Parameters<typeof MayTurns>[0]> = {}) {
  return {
    which: "queue" as const,
    sessionId: "s-1",
    entries: [ENTRY],
    history: undefined,
    historyBefore: undefined,
    archived: undefined,
    archiveArmed: false,
    pending: undefined,
    notice: undefined,
    onBack: () => {},
    onRefresh: () => {},
    onOlder: () => {},
    onSend: vi.fn(),
    onRemove: vi.fn(),
    onArchive: () => {},
    onCancelArchive: () => {},
    rewindArmed: undefined,
    rewindConfirming: false,
    restoredDraft: undefined,
    onConsumeRestored: () => {},
    onRewind: () => {},
    onCancelRewind: () => {},
    ...over,
  };
}

afterEach(cleanup);

describe("MayTurns queue", () => {
  it("lists entries and sends a drafted queue message", async () => {
    const onSend = vi.fn();
    const view = render(() => <MayTurns {...base({ onSend })} />);
    expect(view.getByText(/later 中文 日本語 한국어/)).toBeTruthy();
    const box = view.getByLabelText("Message");
    fireEvent.input(box, { target: { value: "run next" } });
    fireEvent.click(view.getByRole("button", { name: "Queue" }));
    expect(onSend).toHaveBeenCalledWith("queue", "run next", [], expect.any(Function));
  });

  it("confirms a pending entry's removal with its target", () => {
    const onRemove = vi.fn();
    const view = render(() => <MayTurns {...base({ onRemove })} />);
    fireEvent.click(view.getByRole("button", { name: "Remove" }));
    fireEvent.click(view.getAllByRole("button", { name: "Remove" })[1]!);
    expect(onRemove).toHaveBeenCalledWith(ENTRY.target);
  });

  it("a picked mention joins the draft's send", async () => {
    const onSend = vi.fn();
    const view = render(() => <MayTurns {...base({ onSend })} />);
    fireEvent.click(view.getByRole("button", { name: "@ Mention" }));
    await waitFor(() => view.getByRole("button", { name: "notes.txt" }));
    fireEvent.click(view.getByRole("button", { name: "notes.txt" }));
    const box = view.getByLabelText("Message");
    fireEvent.input(box, { target: { value: "look" } });
    fireEvent.click(view.getByRole("button", { name: "Steer" }));
    expect(onSend).toHaveBeenCalledWith(
      "steer",
      "look",
      [{ kind: "mention", path: "notes.txt" }],
      expect.any(Function),
    );
  });

  it("the draft clears only after the send's own success", async () => {
    let sent: (() => void) | undefined;
    const onSend = vi.fn((_m: unknown, _c: unknown, _a: unknown, ok: () => void) => {
      sent = ok;
    });
    const view = render(() => <MayTurns {...base({ onSend })} />);
    const box = view.getByLabelText("Message");
    fireEvent.input(box, { target: { value: "keep me on refusal" } });
    fireEvent.click(view.getByRole("button", { name: "Queue" }));
    // The click alone does not clear — the reply decides.
    expect((box as HTMLTextAreaElement).value).toBe("keep me on refusal");
    sent!();
    await waitFor(() => expect((box as HTMLTextAreaElement).value).toBe(""));
  });

  it("a blank draft sends nothing", () => {
    const onSend = vi.fn();
    const view = render(() => <MayTurns {...base({ onSend })} />);
    fireEvent.click(view.getByRole("button", { name: "Send now" }));
    expect(onSend).not.toHaveBeenCalled();
  });
});

describe("MayTurns history", () => {
  it("lists stored rows and asks for the older page", () => {
    const onOlder = vi.fn();
    const view = render(() => (
      <MayTurns
        {...base({
          which: "history",
          entries: undefined,
          history: [
            {
              kind: "user",
              id: "40",
              text: "earlier 中文 日本語 한국어",
              attachments: [],
            },
            {
              kind: "tool",
              id: "41",
              name: "terminal",
              arguments: "ls",
              status: "done",
              result: "ok",
            },
          ],
          historyBefore: "40",
          onOlder,
        })}
      />
    ));
    expect(view.getByText(/earlier 中文 日本語 한국어/)).toBeTruthy();
    expect(view.getByText(/terminal ls \[done\] ⇒ ok/)).toBeTruthy();
    fireEvent.click(view.getByRole("button", { name: "Older" }));
    expect(onOlder).toHaveBeenCalled();
  });

  it("offers the native archive, armed with the confirm's own label", () => {
    const onArchive = vi.fn();
    const view = render(() => (
      <MayTurns
        {...base({
          which: "history",
          entries: undefined,
          history: [],
          archived: false,
          onArchive,
        })}
      />
    ));
    fireEvent.click(view.getByRole("button", { name: "Archive" }));
    expect(onArchive).toHaveBeenCalled();
    // Armed — the confirm names the side effect, not just the verb.
    const armed = render(() => (
      <MayTurns
        {...base({
          which: "history",
          entries: undefined,
          history: [],
          archived: false,
          archiveArmed: true,
        })}
      />
    ));
    expect(armed.getByRole("button", { name: "Archive May session and unpin?" })).toBeTruthy();
    const reopen = render(() => (
      <MayTurns
        {...base({
          which: "history",
          entries: undefined,
          history: [],
          archived: true,
          archiveArmed: true,
        })}
      />
    ));
    expect(reopen.getByRole("button", { name: "Reopen May session?" })).toBeTruthy();
  });
});
