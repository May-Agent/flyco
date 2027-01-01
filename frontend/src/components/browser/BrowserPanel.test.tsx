import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@solidjs/testing-library";
import type { BrowserListener } from "../../api/browser";
import type { BrowserPhase } from "../../api/client";

const browserState = vi.hoisted(() => ({
  feedState: "live" as string,
  watcher: "w-1" as string | null,
  failure: null as unknown,
  listener: null as BrowserListener | null,
  disposeFeed: vi.fn(),
  actionCalls: [] as { id: string; request: { watcher: string; revision: string; action: unknown } }[],
  holdAnswers: false,
  heldAnswers: [] as (() => void)[],
}));

vi.mock("../../api/browser", () => ({
  createBrowserFeed: vi.fn((_sessionId: string, options: { listener: BrowserListener }) => {
    browserState.listener = options.listener;
    return {
      state: () => browserState.feedState,
      watcher: () => browserState.watcher,
      failure: () => browserState.failure,
      dispose: browserState.disposeFeed,
    };
  }),
}));

vi.mock("../../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api/client")>();
  return {
    ...actual,
    browserAction: vi.fn((id: string, request: { watcher: string; revision: string; action: unknown }) => {
      browserState.actionCalls.push({ id, request });
      if (browserState.holdAnswers) {
        return new Promise<void>((resolve) => {
          browserState.heldAnswers.push(resolve);
        });
      }
      return Promise.resolve();
    }),
  };
});

import BrowserPanel from "./BrowserPanel";

afterEach(() => {
  for (const resolve of browserState.heldAnswers) {
    resolve();
  }
  vi.clearAllMocks();
  browserState.feedState = "live";
  browserState.watcher = "w-1";
  browserState.failure = null;
  browserState.listener = null;
  browserState.actionCalls = [];
  browserState.holdAnswers = false;
  browserState.heldAnswers = [];
  vi.useRealTimers();
});

/** The feed announces a watcher lease and a state edge. */
function greet(phase: BrowserPhase, mine: boolean, revision = "r1"): void {
  browserState.listener?.hello("w-1");
  browserState.listener?.state({ revision, phase, mine });
}

/** The actions the panel POSTed, flattened. */
function actions(): Record<string, unknown>[] {
  return browserState.actionCalls.map(
    (call) => call.request.action as Record<string, unknown>,
  );
}

/** Give the img the geometry jsdom cannot, so pointer events map. */
function makeImageMappable(container: HTMLElement): void {
  const img = container.querySelector("img")!;
  Object.defineProperty(img, "naturalWidth", { value: 100 });
  Object.defineProperty(img, "naturalHeight", { value: 100 });
  img.getBoundingClientRect = () =>
    ({ left: 0, top: 0, right: 100, bottom: 100, width: 100, height: 100, x: 0, y: 0, toJSON: () => ({}) }) as DOMRect;
}

describe("BrowserPanel", () => {
  it("offers start on an off browser and posts it against the announced epoch", async () => {
    const { findByRole, queryByRole } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("off", false);
    const button = await findByRole("button", { name: "Start browser" });
    fireEvent.click(button);
    expect(actions()).toEqual([{ kind: "start" }]);
    const call = browserState.actionCalls[0]!;
    expect(call.request.watcher).toBe("w-1");
    expect(call.request.revision).toBe("r1");
    expect(queryByRole("button", { name: "Take over" })).toBeNull();
  });

  it("paints each picture the feed carries into the img", async () => {
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    browserState.listener?.picture({ revision: "r1", jpeg: "Zm9v" });
    await vi.waitFor(() => {
      expect(container.querySelector("img")?.src).toBe("data:image/jpeg;base64,Zm9v");
    });
    browserState.listener?.picture({ revision: "r1", jpeg: "YmFy" });
    await vi.waitFor(() => {
      expect(container.querySelector("img")?.src).toBe("data:image/jpeg;base64,YmFy");
    });
  });

  it("takes over only while watching, and waits out the op", async () => {
    const { findByRole } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    const take = await findByRole("button", { name: "Take over" });
    fireEvent.click(take);
    expect(actions()).toEqual([{ kind: "take" }]);
    // While the answer is queued the button stays out of the way — a
    // 202 never grants control.
    expect(take).toBeDisabled();
  });

  it("arms the stop behind a confirmation that cancels clean", async () => {
    const { findByRole } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    fireEvent.click(await findByRole("button", { name: "Stop browser" }));
    expect(actions()).toEqual([]);
    fireEvent.click(await findByRole("button", { name: "Cancel" }));
    // Back to the plain control — nothing posted.
    expect(await findByRole("button", { name: "Stop browser" })).toBeInTheDocument();
    fireEvent.click(await findByRole("button", { name: "Stop browser" }));
    fireEvent.click(await findByRole("button", { name: "Confirm stop" }));
    expect(actions()).toEqual([{ kind: "stop" }]);
  });

  it("never exposes Stop while this panel drives", async () => {
    const { findByRole, queryByRole } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("driving", true);
    expect(queryByRole("button", { name: "Stop browser" })).toBeNull();
    expect(await findByRole("button", { name: "Release" })).toBeInTheDocument();
  });

  it("input is refused until driving and mine, then batches on the spacing", async () => {
    vi.useFakeTimers();
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    fireEvent.keyDown(stage, { key: "a" });
    await vi.advanceTimersByTimeAsync(400);
    expect(actions()).toEqual([]);

    greet("driving", true, "r2");
    fireEvent.keyDown(stage, { key: "a" });
    // Nothing leaves instantly — every batch waits the spacing.
    expect(actions()).toEqual([]);
    await vi.advanceTimersByTimeAsync(400);
    const input = actions().find((a) => a.kind === "input");
    expect(input).toBeDefined();
    expect(input!.events).toEqual([
      { kind: "key", code: "", key: "a", pressed: true },
    ]);
    expect(browserState.actionCalls.at(-1)!.request.revision).toBe("r2");
  });

  it("only the last adjacent move survives a batch", async () => {
    vi.useFakeTimers();
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("driving", true);
    browserState.listener?.picture({ revision: "r1", jpeg: "Zm9v" });
    makeImageMappable(container);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    for (const at of [10, 20, 30]) {
      stage.dispatchEvent(new MouseEvent("pointermove", { clientX: at, clientY: at, bubbles: true }));
    }
    await vi.advanceTimersByTimeAsync(400);
    const input = actions().find((a) => a.kind === "input");
    expect(input!.events).toEqual([{ kind: "move", x: 30, y: 30 }]);
  });

  it("a paste lands as one batch with line breaks folded into Enter", async () => {
    vi.useFakeTimers();
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("driving", true);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    const data = new Map([["text", "a\r\nb"]]);
    const event = new Event("paste", { bubbles: true }) as ClipboardEvent;
    Object.defineProperty(event, "clipboardData", { value: { getData: (t: string) => data.get(t) ?? "" } });
    stage.dispatchEvent(event);
    await vi.advanceTimersByTimeAsync(400);
    const input = actions().find((a) => a.kind === "input");
    expect(input!.events).toEqual([
      { kind: "key", code: "a", key: "a", pressed: true },
      { kind: "key", code: "a", key: "a", pressed: false },
      { kind: "key", code: "Enter", key: "Enter", pressed: true },
      { kind: "key", code: "Enter", key: "Enter", pressed: false },
      { kind: "key", code: "b", key: "b", pressed: true },
      { kind: "key", code: "b", key: "b", pressed: false },
    ]);
  });

  it("release retires the queue and blocks input until the room's next word", async () => {
    vi.useFakeTimers();
    const { findByRole, container } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("driving", true);
    browserState.listener?.picture({ revision: "r1", jpeg: "Zm9v" });
    makeImageMappable(container);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    stage.dispatchEvent(new MouseEvent("pointermove", { clientX: 50, clientY: 50, bubbles: true }));
    fireEvent.click(await findByRole("button", { name: "Release" }));
    expect(actions().map((a) => a.kind)).toEqual(["release"]);
    // Still `driving` on the wire — but the release guard eats the key.
    fireEvent.keyDown(stage, { key: "x" });
    await vi.advanceTimersByTimeAsync(400);
    expect(actions().map((a) => a.kind)).toEqual(["release"]);
    // The room's next edge clears the guard.
    browserState.listener?.state({ revision: "r1", phase: "watching", mine: false });
    await vi.advanceTimersByTimeAsync(10);
    fireEvent.keyDown(stage, { key: "x" });
    await vi.advanceTimersByTimeAsync(400);
    expect(actions().map((a) => a.kind)).toEqual(["release"]);
  });

  it("an input flight and its queue die with a moved revision", async () => {
    vi.useFakeTimers();
    browserState.holdAnswers = true;
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("driving", true);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    fireEvent.keyDown(stage, { key: "a" });
    await vi.advanceTimersByTimeAsync(400);
    // The batch is airborne — the revision moves under it.
    expect(actions().map((a) => a.kind)).toEqual(["input"]);
    browserState.listener?.state({ revision: "r2", phase: "driving", mine: true });
    fireEvent.keyDown(stage, { key: "b" });
    await vi.advanceTimersByTimeAsync(400);
    // The late answer lands — and nothing under "r1" leaves again.
    for (const resolve of browserState.heldAnswers) {
      resolve();
    }
    browserState.heldAnswers = [];
    await vi.advanceTimersByTimeAsync(400);
    const inputs = actions().filter((a) => a.kind === "input");
    const r2 = browserState.actionCalls
      .filter((call) => call.request.revision === "r2")
      .map((call) => (call.request.action as { kind: string }).kind);
    expect(inputs.length).toBe(2);
    expect(r2).toEqual(["input"]);
  });

  it("a fresh hello clears the image, the forms and the queue", async () => {
    const { container, findByPlaceholderText } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("driving", true);
    browserState.listener?.picture({ revision: "r1", jpeg: "Zm9v" });
    const field = await findByPlaceholderText("https://example.com");
    fireEvent.input(field, { target: { value: "https://half-typed" } });
    // A reconnect mints a new lease — the form unmounts with the drive
    // and the picture clears; nothing the old lease touched survives.
    browserState.listener?.hello("w-2");
    expect(container.contains(field)).toBe(false);
    expect(container.querySelector("form")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
  });

  it("address / port / resize controls post their typed actions", async () => {
    const { findByRole, findByPlaceholderText, container, findByLabelText } = render(
      () => <BrowserPanel sessionId="s-1" onError={vi.fn()} />,
    );
    greet("driving", true);
    const selects = () => container.querySelectorAll("select");
    const open = await findByRole("button", { name: "Open" });

    const address = await findByPlaceholderText("https://example.com");
    fireEvent.input(address, { target: { value: "https://wiki.internal/page" } });
    fireEvent.click(open);
    await vi.waitFor(() => expect(open).not.toBeDisabled());
    expect(actions().at(-1)).toEqual({ kind: "navigate", url: "https://wiki.internal/page" });

    // A malformed address is refused, never posted.
    fireEvent.input(address, { target: { value: "not a url" } });
    fireEvent.click(open);
    expect(actions().at(-1)).toEqual({ kind: "navigate", url: "https://wiki.internal/page" });
    expect(address).toHaveAttribute("aria-invalid", "true");

    fireEvent.change(selects()[0]!, { target: { value: "port" } });
    const port = await findByPlaceholderText("3000");
    fireEvent.input(port, { target: { value: "8080" } });
    fireEvent.click(open);
    await vi.waitFor(() => expect(open).not.toBeDisabled());
    expect(actions().at(-1)).toEqual({ kind: "tunnel", port: 8080 });

    // Non-integer ports refuse too.
    fireEvent.input(port, { target: { value: "8080x" } });
    fireEvent.click(open);
    expect(actions().at(-1)).toEqual({ kind: "tunnel", port: 8080 });

    fireEvent.change(selects()[1]!, { target: { value: "custom" } });
    const width = await findByLabelText("Width");
    const height = await findByLabelText("Height");
    fireEvent.input(width, { target: { value: "1024" } });
    fireEvent.input(height, { target: { value: "768" } });
    fireEvent.click(await findByRole("button", { name: "Resize" }));
    expect(actions().at(-1)).toEqual({ kind: "viewport", width: 1024, height: 768 });
  });

  it("an out-of-range custom viewport refuses rather than posts", async () => {
    const { findByRole, findByLabelText, container } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("driving", true);
    const selects = container.querySelectorAll("select");
    fireEvent.change(selects[1]!, { target: { value: "custom" } });
    const width = await findByLabelText("Width");
    const height = await findByLabelText("Height");
    fireEvent.input(width, { target: { value: "8000" } });
    fireEvent.input(height, { target: { value: "9000" } });
    fireEvent.click(await findByRole("button", { name: "Resize" }));
    expect(actions()).toEqual([]);
    expect(width).toHaveAttribute("aria-invalid", "true");
  });

  it("the keyboard action focuses the transient text sink", async () => {
    const { findByRole } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("driving", true);
    const button = await findByRole("button", { name: "Keyboard" });
    fireEvent.click(button);
    const sink = document.querySelector<HTMLInputElement>("input[aria-label^='Type into']");
    expect(sink).not.toBeNull();
    expect(document.activeElement).toBe(sink);
  });

  it("a state edge answers a held take — Release is clickable at once", async () => {
    browserState.holdAnswers = true;
    const { findByRole } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    fireEvent.click(await findByRole("button", { name: "Take over" }));
    // The POST is still airborne — the room's `driving` already settled
    // it, so Release is live before the answer lands.
    browserState.listener?.state({ revision: "r2", phase: "driving", mine: true });
    const release = await findByRole("button", { name: "Release" });
    expect(release).not.toBeDisabled();
    fireEvent.click(release);
    expect(actions().map((a) => a.kind)).toEqual(["take", "release"]);
  });

  it("a take still pending never posts a duplicate take", async () => {
    browserState.holdAnswers = true;
    const { findByRole, queryByRole } = render(() => (
      <BrowserPanel sessionId="s-1" onError={vi.fn()} />
    ));
    greet("watching", false);
    const take = await findByRole("button", { name: "Take over" });
    fireEvent.click(take);
    expect(take).toBeDisabled();
    // A state edge that keeps the phase pending the ask can't re-arm it.
    browserState.listener?.state({ revision: "r1", phase: "taking", mine: false });
    await vi.waitFor(() => {
      expect(queryByRole("button", { name: "Take over" })).toBeNull();
    });
    expect(actions().map((a) => a.kind)).toEqual(["take"]);
  });

  it("a picture arriving on an off browser never paints", async () => {
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("off", false);
    browserState.listener?.picture({ revision: "r1", jpeg: "Zm9v" });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(container.querySelector("img")).toBeNull();
  });

  it("a non-BMP paste types whole scalars, never surrogate halves", async () => {
    vi.useFakeTimers();
    const { container } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("driving", true);
    const stage = container.querySelector<HTMLElement>("[tabindex]")!;
    const event = new Event("paste", { bubbles: true }) as ClipboardEvent;
    Object.defineProperty(event, "clipboardData", {
      value: { getData: (t: string) => (t === "text" ? "😀" : "") },
    });
    stage.dispatchEvent(event);
    await vi.advanceTimersByTimeAsync(400);
    const input = actions().find((a) => a.kind === "input");
    expect(input!.events).toEqual([
      { kind: "key", code: "😀", key: "😀", pressed: true },
      { kind: "key", code: "😀", key: "😀", pressed: false },
    ]);
  });

  it("disposes the feed on unmount — the stream's death is the release", () => {
    const { unmount } = render(() => <BrowserPanel sessionId="s-1" onError={vi.fn()} />);
    greet("watching", false);
    unmount();
    expect(browserState.disposeFeed).toHaveBeenCalled();
  });
});
