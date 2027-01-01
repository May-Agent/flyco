import { afterEach, describe, expect, it, vi } from "vitest";
import { createSignal } from "solid-js";
import { fireEvent, render } from "@solidjs/testing-library";
import type { SessionRelay } from "../../api/relay";

const screenState = vi.hoisted(() => ({
  supported: true,
  feedConstructed: 0,
}));

vi.mock("../../lib/desktopDecoder", () => ({
  desktopDecodeSupported: vi.fn(() => Promise.resolve(screenState.supported)),
  DesktopDecoder: class MockDecoder {
    push() {}
    reset() {}
    dispose() {}
  },
}));

vi.mock("../../api/desktop", () => ({
  createDesktopFeed: vi.fn(() => {
    screenState.feedConstructed += 1;
    return {
      state: () => "live",
      watcher: () => 10,
      failure: () => null,
      dispose: vi.fn(),
    };
  }),
}));

import ScreenPanel from "./ScreenPanel";
import ScreenSwitch from "./ScreenSwitch";

const relay: SessionRelay = {
  state: () => "live",
  failure: () => null,
  events: () => [],
  send: vi.fn(() => Promise.resolve()),
  dispose: vi.fn(),
};

afterEach(() => {
  vi.clearAllMocks();
  screenState.supported = true;
  screenState.feedConstructed = 0;
});

describe("ScreenPanel", () => {
  it("a disabled screen offers enable and opens no stream", async () => {
    const mount = render(() => (
      <ScreenPanel
        sessionId="s-1"
        relay={relay}
        computerUse={false}
        onComputerUse={vi.fn()}
        onError={vi.fn()}
      />
    ));
    expect(await mount.findByText("Screen off")).toBeInTheDocument();
    expect(
      mount.queryByRole("button", { name: "Enable screen" }),
    ).not.toBeNull();
    // Nothing lazy, nothing streaming — the impl never mounted.
    await new Promise((r) => setTimeout(r, 30));
    expect(screenState.feedConstructed).toBe(0);
  });

  it("enabling the flag mounts the same live panel", async () => {
    const [computerUse, setComputerUse] = createSignal(false);
    const mount = render(() => (
      <ScreenPanel
        sessionId="s-1"
        relay={relay}
        computerUse={computerUse()}
        onComputerUse={vi.fn(() => {
          setComputerUse(true);
          return Promise.resolve();
        })}
        onError={vi.fn()}
      />
    ));
    fireEvent.click(
      await mount.findByRole("button", { name: "Enable screen" }),
    );
    fireEvent.click(await mount.findByRole("button", { name: "Enable" }));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    expect(await mount.findByText("Watching")).toBeInTheDocument();
  });
});

describe("ScreenSwitch", () => {
  it("cancel asks nothing", async () => {
    const onComputerUse = vi.fn();
    const mount = render(() => (
      <ScreenSwitch
        sessionId="s-1"
        enabled={false}
        onComputerUse={onComputerUse}
        onError={vi.fn()}
      />
    ));
    fireEvent.click(
      await mount.findByRole("button", { name: "Enable screen" }),
    );
    expect(await mount.findByText("Enable screen?")).toBeInTheDocument();
    fireEvent.click(await mount.findByRole("button", { name: "Cancel" }));
    expect(onComputerUse).not.toHaveBeenCalled();
    expect(mount.queryByText("Enable screen?")).toBeNull();
  });

  it("confirm submits exactly the captured target once", async () => {
    let resolveUse!: () => void;
    const onComputerUse = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveUse = resolve;
        }),
    );
    const mount = render(() => (
      <ScreenSwitch
        sessionId="s-1"
        enabled={false}
        onComputerUse={onComputerUse}
        onError={vi.fn()}
      />
    ));
    fireEvent.click(
      await mount.findByRole("button", { name: "Enable screen" }),
    );
    const confirm = await mount.findByRole("button", { name: "Enable" });
    fireEvent.click(confirm);
    fireEvent.click(confirm);
    expect(onComputerUse).toHaveBeenCalledTimes(1);
    expect(onComputerUse).toHaveBeenCalledWith("s-1", true);
    resolveUse();
    await vi.waitFor(() =>
      expect(mount.queryByText("Enable screen?")).toBeNull(),
    );
  });

  it("disabling confirms with the danger tone and the opposite direction", async () => {
    const onComputerUse = vi.fn(() => Promise.resolve());
    const mount = render(() => (
      <ScreenSwitch
        sessionId="s-1"
        enabled={true}
        onComputerUse={onComputerUse}
        onError={vi.fn()}
      />
    ));
    fireEvent.click(
      await mount.findByRole("button", { name: "Disable screen" }),
    );
    expect(await mount.findByText("Disable screen?")).toBeInTheDocument();
    fireEvent.click(await mount.findByRole("button", { name: "Disable" }));
    await vi.waitFor(() =>
      expect(onComputerUse).toHaveBeenCalledWith("s-1", false),
    );
  });

  it("a session change under a pending arm retires it without submitting", async () => {
    const [sessionId, setSessionId] = createSignal("s-1");
    const onComputerUse = vi.fn(() => new Promise<void>(() => {}));
    const mount = render(() => (
      <ScreenSwitch
        sessionId={sessionId()}
        enabled={false}
        onComputerUse={onComputerUse}
        onError={vi.fn()}
      />
    ));
    fireEvent.click(
      await mount.findByRole("button", { name: "Enable screen" }),
    );
    await mount.findByText("Enable screen?");

    // The session switched under the open question — the arm is dead.
    setSessionId("s-2");
    await vi.waitFor(() =>
      expect(mount.queryByText("Enable screen?")).toBeNull(),
    );
    expect(onComputerUse).not.toHaveBeenCalled();
  });
});
