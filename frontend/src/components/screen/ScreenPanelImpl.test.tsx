import { afterEach, describe, expect, it, vi } from "vitest";
import { createSignal } from "solid-js";
import { fireEvent, render } from "@solidjs/testing-library";
import type { SessionRelay } from "../../api/relay";

const screenState = vi.hoisted(() => ({
  supported: true,
  watcher: 10 as number | null,
  feedConstructed: 0,
  takeoverCalls: [] as { watcher: number; active: boolean }[],
  inputCalls: [] as unknown[],
  disposeFeed: vi.fn(),
  helloCb: null as ((h: { watcher: number; takeover: boolean }) => void) | null,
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
  createDesktopFeed: vi.fn((_sessionId: string, options: { listener: { hello: (h: { watcher: number; takeover: boolean }) => void } }) => {
    screenState.feedConstructed += 1;
    screenState.helloCb = options.listener.hello;
    return {
      state: () => "live",
      watcher: () => screenState.watcher,
      failure: () => null,
      dispose: screenState.disposeFeed,
    };
  }),
}));

vi.mock("../../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../api/client")>();
  return {
    ...actual,
    desktopTakeover: vi.fn((_id: string, req: { watcher: number; active: boolean }) => {
      screenState.takeoverCalls.push(req);
      return Promise.resolve();
    }),
    desktopInput: vi.fn((_id: string, req: unknown) => {
      screenState.inputCalls.push(req);
      return Promise.resolve();
    }),
  };
});

import ScreenPanelImpl from "./ScreenPanelImpl";
import * as client from "../../api/client";
import { ApiProblem } from "../../api/problem";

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
  screenState.watcher = 10;
  screenState.feedConstructed = 0;
  screenState.takeoverCalls = [];
  screenState.inputCalls = [];
  screenState.helloCb = null;
});

describe("ScreenPanelImpl", () => {
  it("does not construct DesktopFeed when WebCodecs is unsupported", async () => {
    screenState.supported = false;
    const { findByText } = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));

    expect(
      await findByText(/cannot decode AV1/),
    ).toBeInTheDocument();
    expect(screenState.feedConstructed).toBe(0);
  });

  it("constructs DesktopFeed only after support resolves true and focuses stage on pointerdown while driving", async () => {
    const { findByRole } = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));

    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    const takeOver = await findByRole("button", { name: "Take over" });
    fireEvent.click(takeOver);

    const releaseBtn = await findByRole("button", { name: "Release" });
    expect(releaseBtn).toBeInTheDocument();

    const stage = releaseBtn.closest("div")!.nextElementSibling as HTMLElement;
    const focusSpy = vi.spyOn(stage, "focus");
    stage.setPointerCapture = vi.fn();
    fireEvent.pointerDown(stage, { pointerId: 1, button: 0 });
    expect(focusSpy).toHaveBeenCalled();
  });

  it("ignores stale takeOver resolution when watcher changes mid-flight and guards release with takeoverBusy", async () => {
    let resolveTakeover!: () => void;
    const [watcher, setWatcher] = createSignal<number | null>(10);

    const { createDesktopFeed } = await import("../../api/desktop");
    vi.mocked(createDesktopFeed).mockImplementationOnce((_id, options) => {
      screenState.feedConstructed += 1;
      screenState.helloCb = options.listener.hello;
      return {
        state: () => "live",
        watcher,
        failure: () => null,
        dispose: screenState.disposeFeed,
      };
    });

    vi.mocked(client.desktopTakeover).mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          resolveTakeover = resolve;
        }),
    );

    const { findByRole, queryByRole } = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));

    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await findByRole("button", { name: "Take over" }));

    // Watcher changes before takeover resolves.
    setWatcher(11);
    resolveTakeover();
    await Promise.resolve();
    await Promise.resolve();

    // Must not flip to Release/driving for the superseded watcher.
    expect(queryByRole("button", { name: "Release" })).toBeNull();
    // The landed POST flipped a real lease — it releases itself, once,
    // naming the OLD watcher.
    await vi.waitFor(() =>
      expect(screenState.takeoverCalls).toContainEqual({
        watcher: 10,
        active: false,
      }),
    );
  });

  it("serializes desktopInput POSTs instead of sending concurrent batches", async () => {
    let resolveInput!: () => void;
    vi.mocked(client.desktopInput).mockImplementationOnce(
      (_id, req) => {
        screenState.inputCalls.push(req);
        return new Promise<void>((resolve) => {
          resolveInput = resolve;
        });
      },
    );

    const { findByRole } = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));

    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await findByRole("button", { name: "Take over" }));
    const releaseBtn = await findByRole("button", { name: "Release" });
    const stage = releaseBtn.closest("div")!.nextElementSibling as HTMLElement;

    fireEvent.keyDown(stage, { code: "KeyA", key: "a" });
    fireEvent.keyDown(stage, { code: "KeyB", key: "b" });
    expect(client.desktopInput).toHaveBeenCalledTimes(1);

    resolveInput();
    await vi.waitFor(() => expect(client.desktopInput).toHaveBeenCalledTimes(2));
  });

  it("a held input's stale rejection never kills a reacquired lease", async () => {
    // Hold the first input flight for watcher 10, buffer a 2nd key
    // behind it, then the stream hello replaces the watcher.
    let rejectInput!: (e: unknown) => void;
    vi.mocked(client.desktopInput)
      .mockImplementationOnce((_id, req) => {
        screenState.inputCalls.push(req);
        return new Promise<void>((_res, rej) => {
          rejectInput = rej;
        });
      })
      .mockImplementation((_id, req) => {
        screenState.inputCalls.push(req);
        return Promise.resolve();
      });

    const onError = vi.fn();
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={onError}
        />
    ));

    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    const releaseBtn = await mount.findByRole("button", { name: "Release" });
    const stage = releaseBtn.closest("div")!.nextElementSibling as HTMLElement;

    fireEvent.keyDown(stage, { code: "KeyA", key: "a" }); // flight 1 (held)
    fireEvent.keyDown(stage, { code: "KeyB", key: "b" }); // buffered
    expect(client.desktopInput).toHaveBeenCalledTimes(1);
    expect((screenState.inputCalls[0] as { watcher: number }).watcher).toBe(10);

    // Reconnect: hello mints watcher 11 — old lease + flight die.
    screenState.watcher = 11;
    screenState.helloCb?.call(null, { watcher: 11, takeover: false });
    await vi.waitFor(() =>
      expect(mount.queryByRole("button", { name: "Take over" })).not.toBeNull(),
    );

    // Reacquire under watcher 11, then the stale flight rejects late.
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    await mount.findByRole("button", { name: "Release" });
    rejectInput(new ApiProblem(
      {
        type: "https://flyco.dev/problems/desktop-takeover-required",
        status: 409,
        title: "Conflict",
        detail: "",
      },
    ));
    await Promise.resolve();
    await Promise.resolve();

    // Still driving under 11 — the stale 409 changed nothing.
    expect(mount.queryByRole("button", { name: "Release" })).not.toBeNull();
    const stage11 = mount.container.querySelector("canvas")!.parentElement as HTMLElement;
    fireEvent.keyDown(stage11, { code: "KeyC", key: "c" });
    await vi.waitFor(() => expect(client.desktopInput).toHaveBeenCalledTimes(2));
    expect((screenState.inputCalls[1] as { watcher: number }).watcher).toBe(11);
    expect(onError).not.toHaveBeenCalled();
  });

  it("release then reacquire on the same watcher id stays clean", async () => {
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    const releaseBtn = await mount.findByRole("button", { name: "Release" });
    const stage = releaseBtn.closest("div")!.nextElementSibling as HTMLElement;

    // Send a key, then release — nothing may send during the release.
    fireEvent.keyDown(stage, { code: "KeyA", key: "a" });
    await vi.waitFor(() => expect(screenState.inputCalls.length).toBe(1));
    fireEvent.click(releaseBtn);
    await mount.findByRole("button", { name: "Take over" });
    expect(screenState.inputCalls.length).toBe(1);
    expect(screenState.takeoverCalls.at(-1)).toEqual({ watcher: 10, active: false });

    // Reacquire on the same watcher id — input must target watcher 10.
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    await mount.findByRole("button", { name: "Release" });
    await new Promise((r) => setTimeout(r, 0)); // takeoverBusy clears in finally
    expect(screenState.takeoverCalls.at(-1)).toEqual({ watcher: 10, active: true });
    fireEvent.keyDown(stage, { code: "KeyC", key: "c" });
    await vi.waitFor(() => expect(screenState.inputCalls.length).toBe(2));
    expect((screenState.inputCalls[1] as { watcher: number }).watcher).toBe(10);
  });

  it("a lost watcher or failed feed drops the drive and the backlog", async () => {
    const { createDesktopFeed } = await import("../../api/desktop");
    const [watcher, setWatcher] = createSignal<number | null>(10);
    vi.mocked(createDesktopFeed).mockImplementationOnce((_id, options) => {
      screenState.feedConstructed += 1;
      screenState.helloCb = options.listener.hello;
      return {
        state: () => "live",
        watcher,
        failure: () => null,
        dispose: screenState.disposeFeed,
      };
    });
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    await mount.findByRole("button", { name: "Release" });

    // Stream drops its watcher (failure) — the drive dies BEFORE any
    // key is pressed, not when the next key would flush.
    setWatcher(null);
    await vi.waitFor(() =>
      expect(mount.queryByRole("button", { name: "Take over" })).not.toBeNull(),
    );
    fireEvent.keyDown(
      mount.container.querySelector("canvas")!.parentElement as HTMLElement,
      { code: "KeyA", key: "a" },
    );
    await new Promise((r) => setTimeout(r, 120));
    expect(client.desktopInput).not.toHaveBeenCalled();
  });

  it("a session switch releases the old lease and builds exactly one fresh feed", async () => {
    const [sid, setSid] = createSignal("s-1");
    // Drive under the old session.
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId={sid()}
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    await mount.findByRole("button", { name: "Release" });

    // Switch sessions — old mount unmounts: lease released to s-1,
    // exactly one fresh feed built for s-2.
    setSid("s-2");
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(2));
    expect(vi.mocked(client.desktopTakeover)).toHaveBeenCalledWith("s-1", {
      watcher: 10,
      active: false,
    });
  });

  it("a 429 stops input for the whole wait, then only fresh keys send", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      let calls = 0;
      vi.mocked(client.desktopInput).mockImplementation((_id, req) => {
        screenState.inputCalls.push(req);
        calls += 1;
        if (calls === 1) {
          return Promise.reject(
            new ApiProblem(
              {
                type: "https://flyco.dev/problems/request-budget-exhausted",
                status: 429,
                title: "Too Many Requests",
                detail: "slow down",
              },
              5_000,
            ),
          );
        }
        return Promise.resolve();
      });

      const onError = vi.fn();
      const mount = render(() => (
        <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={onError}
        />
      ));
      await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
      fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
      const stage = (await mount.findByRole("button", { name: "Release" }))
        .closest("div")!.nextElementSibling as HTMLElement;

      fireEvent.keyDown(stage, { code: "KeyA", key: "a" });
      await vi.waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
      expect(screenState.inputCalls.length).toBe(1);

      // Keys during the Retry-After window never leave — and the
      // buffered backlog was already dropped.
      fireEvent.keyDown(stage, { code: "KeyB", key: "b" });
      await vi.advanceTimersByTimeAsync(200);
      expect(screenState.inputCalls.length).toBe(1);

      // A reconnect inside the wait mints a new watcher and a fresh
      // takeover — the cooldown still holds: KeyD does not fly.
      screenState.watcher = 11;
      screenState.helloCb?.call(null, { watcher: 11, takeover: false });
      fireEvent.click(
        await mount.findByRole("button", { name: "Take over" }),
      );
      await mount.findByRole("button", { name: "Release" });
      await new Promise((r) => setTimeout(r, 0));
      fireEvent.keyDown(stage, { code: "KeyD", key: "d" });
      await vi.advanceTimersByTimeAsync(200);
      expect(screenState.inputCalls.length).toBe(1);

      // After the wait, only the NEW key goes out.
      await vi.advanceTimersByTimeAsync(5_000);
      fireEvent.keyDown(stage, { code: "KeyC", key: "c" });
      await vi.waitFor(() => expect(screenState.inputCalls.length).toBe(2));
      const last = screenState.inputCalls[1] as {
        events: { code: string }[];
      };
      expect(last.events.map((e) => e.code)).toEqual(["KeyC"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a takeover resolve after relay-reported release never restores the drive", async () => {
    let resolveTakeover!: () => void;
    vi.mocked(client.desktopTakeover).mockImplementationOnce(
      () => new Promise<void>((resolve) => { resolveTakeover = resolve; }),
    );
    const [events, setEvents] = createSignal<
      ReturnType<SessionRelay["events"]>
    >([]);
    const liveRelay: SessionRelay = { ...relay, events };
    const mount = render(() => (
      <ScreenPanelImpl
            sessionId="s-1"
            relay={liveRelay}
            onComputerUse={vi.fn()}
            onError={vi.fn()}
          />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));

    // Room reports the takeover is off while our POST is in flight.
    setEvents([
      { event: { type: "desktop_takeover", active: false }, atUnix: 0 } as never,
    ]);
    resolveTakeover();
    await Promise.resolve();
    await Promise.resolve();
    expect(mount.queryByRole("button", { name: "Release" })).toBeNull();
  });

  it("unmount releases the held lease once", async () => {
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    await mount.findByRole("button", { name: "Release" });
    mount.unmount();
    expect(screenState.disposeFeed).toHaveBeenCalled();
    expect(vi.mocked(client.desktopTakeover)).toHaveBeenCalledWith("s-1", {
      watcher: 10,
      active: false,
    });
  });

  it("a takeover that resolves after unmount releases the watcher it acquired", async () => {
    let resolveTakeover!: () => void;
    vi.mocked(client.desktopTakeover).mockImplementationOnce(
      (_id, req) => {
        screenState.takeoverCalls.push(req);
        return new Promise<void>((resolve) => {
          resolveTakeover = resolve;
        });
      },
    );
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Take over" }));
    mount.unmount();
    resolveTakeover();
    await Promise.resolve();
    await Promise.resolve();
    expect(screenState.takeoverCalls).toContainEqual({
      watcher: 10,
      active: false,
    });
  });

  it("shows the disable switch while watching, hides it while the screen is driven", async () => {
    const [events, setEvents] = createSignal<
      ReturnType<SessionRelay["events"]>
    >([]);
    const liveRelay: SessionRelay = { ...relay, events };
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={liveRelay}
          onComputerUse={vi.fn()}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));

    // Nobody drives — the switch is offered.
    const disable = await mount.findByRole("button", { name: "Disable screen" });
    expect(disable).toBeInTheDocument();

    // Another watcher owns the drive — no disable.
    setEvents([
      { event: { type: "desktop_takeover", active: true }, atUnix: 0 } as never,
    ]);
    await vi.waitFor(() =>
      expect(mount.queryByRole("button", { name: "Disable screen" })).toBeNull(),
    );
  });

  it("confirming the disable switch calls onComputerUse for this session", async () => {
    const onComputerUse = vi.fn(() => Promise.resolve());
    const mount = render(() => (
      <ScreenPanelImpl
          sessionId="s-1"
          relay={relay}
          onComputerUse={onComputerUse}
          onError={vi.fn()}
        />
    ));
    await vi.waitFor(() => expect(screenState.feedConstructed).toBe(1));
    fireEvent.click(await mount.findByRole("button", { name: "Disable screen" }));
    fireEvent.click(await mount.findByRole("button", { name: "Disable" }));
    await vi.waitFor(() =>
      expect(onComputerUse).toHaveBeenCalledWith("s-1", false),
    );
    expect(onComputerUse).toHaveBeenCalledTimes(1);
  });
});
