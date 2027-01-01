import { cleanup, fireEvent, render, within } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";

const SESSION = "0190e8c6-0000-7000-8000-000000000001";

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function mayCalls(): Array<Record<string, unknown>> {
  return vi
    .mocked(fetch)
    .mock.calls.filter(([input]) =>
      String(input instanceof Request ? input.url : input).endsWith(
        `/v1/sessions/${SESSION}/may`,
      ),
    )
    .map(([, init]) => JSON.parse(String(init?.body ?? "null")));
}

function mockMay(
  handler: (
    body: Record<string, unknown>,
  ) =>
    | Record<string, unknown>
    | Response
    | Promise<Record<string, unknown> | Response>,
) {
  const base = vi.mocked(fetch).getMockImplementation();
  vi.mocked(fetch).mockImplementation((input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
      const body = JSON.parse(String(init?.body ?? "null"));
      return Promise.resolve(handler(body)).then((body) =>
        body instanceof Response ? body : ok(body),
      );
    }
    return base!(input, init);
  });
}

const PEER_ACTIVE = {
  id: "0190e8c6-0000-7000-8000-0000000000aa",
  title: "Build worker",
  state: "active",
  activity: "working",
  machine: "m-1",
  region: "us-east-1",
  machineType: "m7i.xlarge",
};
const PEER_PAUSED = {
  id: "0190e8c6-0000-7000-8000-0000000000bb",
  title: "Paused bot",
  state: "paused",
  activity: "idle",
  machine: null,
  region: null,
  machineType: null,
};

const peersView = () => ({
  kind: "workspace",
  view: { kind: "peers", peers: [PEER_ACTIVE, PEER_PAUSED] },
});

const emptyPeersView = () => ({
  kind: "workspace",
  view: { kind: "peers", peers: [] },
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("May session peers", () => {
  it("lists peers and only a confirmed contact sends the peer's own row", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "contact_peer") {
        return {
          kind: "workspace",
          view: {
            kind: "peer_result",
            mode: "message",
            sender: SESSION,
            peer: PEER_ACTIVE.id,
            answer: null,
          },
        };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    const peersButtons = mount.getAllByRole("button", { name: "Peers" });
    fireEvent.click(peersButtons[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    // The paused row is listed but takes no channel.
    expect(mount.getByText("Paused bot")).toBeTruthy();
    const pausedButtons = mount
      .getByText("Paused bot")
      .closest("li")!
      .querySelectorAll("button");
    pausedButtons.forEach((b) => expect(b).toBeDisabled());

    // The header bar — Back and Refresh always present.
    expect(mount.getByRole("button", { name: "Back" })).toBeTruthy();
    const peersReads = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "peers",
      ).length;
    click("Refresh");
    await vi.waitFor(() => {
      expect(peersReads()).toBe(2);
      // The reply landed — the controls are live again.
      expect(mount.getByRole("button", { name: "Refresh" })).not.toBeDisabled();
    });

    // Draft → review → only Confirm sends.
    const activeRow = mount.getByText("Build worker").closest("li")!;
    within(activeRow).getByRole("button", { name: "Message" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "the export is done" },
    });
    click("Review");
    await vi.waitFor(() =>
      expect(mount.getByText(/Queue message for Build worker/)).toBeTruthy(),
    );
    expect(
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      ),
    ).toHaveLength(0);
    click("Confirm");
    await vi.waitFor(() => {
      const calls = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      );
      expect(calls).toHaveLength(1);
      const request = calls[0]!.request as {
        peer: { id: string; title: string; machineType: string | null };
        mode: string;
        text: string;
      };
      expect(request.peer.id).toBe(PEER_ACTIVE.id);
      expect(request.peer.machineType).toBe("m7i.xlarge");
      expect(request.mode).toBe("message");
      expect(request.text).toBe("the export is done");
    });
    // The private result shows the queue ack, never chat text.
    await vi.waitFor(() =>
      expect(mount.getByText("Message queued")).toBeTruthy(),
    );
  });

  it("a private question carries question mode and shows only the answer", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "contact_peer") {
        return {
          kind: "workspace",
          view: {
            kind: "peer_result",
            mode: "btw",
            sender: SESSION,
            peer: PEER_ACTIVE.id,
            answer: "conf/settings.toml",
          },
        };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    const peersButtons = mount.getAllByRole("button", { name: "Peers" });
    fireEvent.click(peersButtons[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    within(
      mount.getByText("Build worker").closest("li")!,
    ).getByRole("button", { name: "Private question" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "where is the config?" },
    });
    click("Review");
    click("Confirm");
    await vi.waitFor(() => {
      const calls = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      );
      expect(calls).toHaveLength(1);
      expect((calls[0]!.request as { mode: string }).mode).toBe("btw");
    });
    await vi.waitFor(() =>
      expect(mount.getByText("conf/settings.toml")).toBeTruthy(),
    );
    // The typed question never lands in a transcript.
    expect(mount.queryByText("where is the config?")).toBeNull();
  });

  it("a held contact's late reply never lands; reconnect re-reads once, never resends", async () => {
    let release: ((body: Record<string, unknown>) => void) | undefined;
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "contact_peer") {
        return new Promise<Record<string, unknown>>((resolve) => {
          release = resolve;
        });
      }
      return { kind: "refused", message: "unexpected" };
    });
    const [up, setUp] = createSignal(true);
    const mount = render(() => (
      <MayActions sessionId={SESSION} machineUp={up()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    const contactCalls = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      ).length;
    const peersReads = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "peers",
      ).length;

    // Confirm sends the one contact — held upstream.
    within(
      mount.getByText("Build worker").closest("li")!,
    ).getByRole("button", { name: "Message" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "held text" },
    });
    click("Review");
    click("Confirm");
    await vi.waitFor(() => expect(contactCalls()).toBe(1));

    // The relay drops mid-request: sheet, pending and result die.
    setUp(false);
    await vi.waitFor(() =>
      expect(mount.getByText(/Could not read peers/)).toBeTruthy(),
    );
    // The late reply lands nowhere.
    release?.({
      kind: "workspace",
      view: {
        kind: "peer_result",
        mode: "message",
        sender: SESSION,
        peer: PEER_ACTIVE.id,
        answer: null,
      },
    });
    await new Promise((r) => setTimeout(r, 20));
    expect(mount.queryByText("Message queued")).toBeNull();

    // Reconnect: exactly one re-read, never a re-send.
    setUp(true);
    await vi.waitFor(() => expect(peersReads()).toBe(2));
    expect(contactCalls()).toBe(1);
    await vi.waitFor(() =>
      expect(mount.getByText("Build worker")).toBeTruthy(),
    );
  });

  it("cancel returns to the listing; an empty world still refreshes and backs out", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return emptyPeersView();
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() =>
      expect(mount.getByText("No other May sessions are running.")).toBeTruthy(),
    );
    const peersReads = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "peers",
      ).length;
    click("Refresh");
    await vi.waitFor(() => {
      expect(peersReads()).toBe(2);
      expect(mount.getByRole("button", { name: "Refresh" })).not.toBeDisabled();
    });
    // Back leaves the surface entirely.
    click("Back");
    await vi.waitFor(() =>
      expect(mount.queryByLabelText("Session peers")).toBeNull(),
    );
  });

  it("a fresh listing or an invalidation retires the draft and the arm", async () => {
    let answers = 0;
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        answers += 1;
        return peersView();
      }
      if (request.kind === "contact_peer") {
        return {
          kind: "workspace",
          view: {
            kind: "peer_result",
            mode: "message",
            sender: SESSION,
            peer: PEER_ACTIVE.id,
            answer: null,
          },
        };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => {
      const [section, setSection] = createSignal<boolean>();
      return (
        <>
          <button onClick={() => setSection(true)}>poke</button>
          <MayActions sessionId={SESSION} workSection={section() === true ? { type: "may_work_changed", section: "all" } : null} />
        </>
      );
    });
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    const peersButtons = mount.getAllByRole("button", { name: "Peers" });
    fireEvent.click(peersButtons[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    within(
      mount.getByText("Build worker").closest("li")!,
    ).getByRole("button", { name: "Message" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "draft to drop" },
    });
    click("Review");
    await vi.waitFor(() =>
      expect(mount.getByText(/Queue message for Build worker/)).toBeTruthy(),
    );
    // An invalidation drops the arm and re-reads the listing.
    fireEvent.click(mount.getByText("poke"));
    await vi.waitFor(() => expect(answers).toBeGreaterThanOrEqual(2));
    await vi.waitFor(() =>
      expect(mount.queryByText(/Queue message for Build worker/)).toBeNull(),
    );
    expect(
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      ),
    ).toHaveLength(0);
  });
});

const NATIVE_PEER = {
  machine: "mac-mini",
  session: "s-1",
  title: "Home build",
  running: false,
  suspended: false,
};
const NATIVE_SUSPENDED = {
  machine: "cloud",
  session: "c-1",
  title: "Cold home",
  running: false,
  suspended: true,
};

const nativePeersView = () => ({
  kind: "workspace",
  view: {
    kind: "native_peers",
    directory: {
      peers: [NATIVE_PEER, NATIVE_SUSPENDED],
      unavailable: ["Tailscale"],
    },
  },
});

describe("May network peers", () => {
  it("the selector reads the native directory and only its own requests", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return nativePeersView();
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    // The selector reads the discovered network — never the Flyco route.
    const nativeReads = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "native_peers",
      ).length;
    click("May network");
    await vi.waitFor(() => {
      expect(nativeReads()).toBe(1);
      expect(mount.getByText("Home build")).toBeTruthy();
      expect(mount.getByText(/Tailscale/)).toBeTruthy();
      // The reply landed — the controls are live again.
      expect(mount.getByRole("button", { name: "Refresh" })).not.toBeDisabled();
    });
    // liveness labels, and the suspended row takes no channel.
    expect(mount.getByText("suspended")).toBeTruthy();
    const suspended = mount.getByText("Cold home").closest("li")!;
    suspended.querySelectorAll("button").forEach((b) =>
      expect(b).toBeDisabled());
    // Refresh re-reads the SAME network.
    click("Refresh");
    await vi.waitFor(() => {
      expect(nativeReads()).toBe(2);
      expect(mount.getByRole("button", { name: "Refresh" })).not.toBeDisabled();
    });
    // Back to Flyco re-reads its own route.
    click("Flyco");
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
  });

  it("a native contact posts the reviewed row and shows only its own answer", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return nativePeersView();
      }
      if (request.kind === "contact_native_peer") {
        return {
          kind: "workspace",
          view: {
            kind: "native_peer_result",
            peer: NATIVE_PEER,
            mode: "btw",
            answer: "conf/settings.toml",
          },
        };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    click("May network");
    await vi.waitFor(() => expect(mount.getByText("Home build")).toBeTruthy());
    within(
      mount.getByText("Home build").closest("li")!,
    ).getByRole("button", { name: "Private question" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "where is the config?" },
    });
    click("Review");
    await vi.waitFor(() =>
      expect(mount.getByText(/Private question for Home build/)).toBeTruthy(),
    );
    click("Confirm");
    await vi.waitFor(() => {
      const calls = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_native_peer",
      );
      expect(calls).toHaveLength(1);
      const request = calls[0]!.request as Record<string, unknown> & {
        peer: Record<string, unknown>;
        mode: string;
        text: string;
      };
      expect(request.peer).toEqual(NATIVE_PEER);
      expect(request.mode).toBe("btw");
      expect(request.text).toBe("where is the config?");
      for (const forged of ["sender", "senderName", "senderAddress", "url"]) {
        expect(request[forged]).toBeUndefined();
      }
    });
    await vi.waitFor(() =>
      expect(mount.getByText("conf/settings.toml")).toBeTruthy(),
    );
    expect(mount.queryByText("where is the config?")).toBeNull();
  });

  it.each([
    {
      name: "an echo for another native peer",
      result: {
        peer: { ...NATIVE_PEER, session: "s-9" },
        mode: "btw",
        answer: "a forged answer",
      },
    },
    {
      name: "an answer bound to a suspended row",
      result: {
        peer: { ...NATIVE_PEER, suspended: true },
        mode: "btw",
        answer: "a suspended answer",
      },
    },
    {
      name: "a blank btw answer",
      result: { peer: NATIVE_PEER, mode: "btw", answer: "   " },
    },
    {
      name: "a question answered on the message channel",
      result: { peer: NATIVE_PEER, mode: "message", answer: null },
    },
  ])("$name is a fixed error, never the answer", async ({ result }) => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return nativePeersView();
      }
      if (request.kind === "contact_native_peer") {
        return {
          kind: "workspace",
          view: { kind: "native_peer_result", ...result },
        };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    click("May network");
    await vi.waitFor(() => expect(mount.getByText("Home build")).toBeTruthy());
    within(
      mount.getByText("Home build").closest("li")!,
    ).getByRole("button", { name: "Private question" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "hi" },
    });
    click("Review");
    click("Confirm");
    await vi.waitFor(() =>
      expect(mount.getByText(/did not match the request/)).toBeTruthy(),
    );
    for (const answer of ["a forged answer", "a suspended answer"]) {
      expect(mount.queryByText(answer)).toBeNull();
    }
    expect(mount.queryByText("Private answer")).toBeNull();
    expect(mount.queryByText("Message queued")).toBeNull();
  });

  it("switching networks retires a draft in flight", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return nativePeersView();
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    within(
      mount.getByText("Build worker").closest("li")!,
    ).getByRole("button", { name: "Message" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "draft under the other network" },
    });
    click("May network");
    await vi.waitFor(() => expect(mount.getByText("Home build")).toBeTruthy());
    expect(mount.queryByLabelText("Private text")).toBeNull();
    expect(mount.queryByText("draft under the other network")).toBeNull();
    expect(
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_peer",
      ),
    ).toHaveLength(0);
  });

  it("a successful native read, then a failed Refresh, shows no prior targets", async () => {
    let native_ok = true;
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return native_ok
          ? nativePeersView()
          : { kind: "refused", message: "the directory is unreachable" };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    click("May network");
    await vi.waitFor(() => {
      expect(mount.getByText("Home build")).toBeTruthy();
      expect(mount.getByRole("button", { name: "Refresh" })).not.toBeDisabled();
    });
    // The refresh fails — the landed directory and its rows are gone.
    native_ok = false;
    click("Refresh");
    await vi.waitFor(() =>
      expect(mount.getByText("Could not read peers")).toBeTruthy(),
    );
    expect(mount.queryByText("Home build")).toBeNull();
    expect(mount.queryByText("Build worker")).toBeNull();
  });

  it("a failed native read clears every listing — no stale targets under either network", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return { kind: "refused", message: "the directory is unreachable" };
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    // The failed switch reads nothing — the Flyco list cleared first.
    click("May network");
    await vi.waitFor(() =>
      expect(mount.getByText("Could not read peers")).toBeTruthy(),
    );
    expect(mount.queryByText("Build worker")).toBeNull();
    // And a failed switch back shows no stale native rows either.
    click("Flyco");
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
  });

  it("the native queued result names the exact machine:session", async () => {
    let answered: Record<string, unknown> = {
      kind: "workspace",
      view: {
        kind: "native_peer_result",
        peer: NATIVE_PEER,
        mode: "message",
        answer: null,
      },
    };
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "peers") {
        return peersView();
      }
      if (request.kind === "native_peers") {
        return nativePeersView();
      }
      if (request.kind === "contact_native_peer") {
        return answered;
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    fireEvent.click(mount.getAllByRole("button", { name: "Peers" })[0]!);
    await vi.waitFor(() => expect(mount.getByText("Build worker")).toBeTruthy());
    click("May network");
    await vi.waitFor(() => expect(mount.getByText("Home build")).toBeTruthy());
    const contact = () =>
      mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "contact_native_peer",
      ).length;

    // The queued message names the exact machine:session it took.
    within(
      mount.getByText("Home build").closest("li")!,
    ).getByRole("button", { name: "Message" }).click();
    fireEvent.input(mount.getByLabelText("Private text"), {
      target: { value: "ship it" },
    });
    click("Review");
    click("Confirm");
    await vi.waitFor(() => {
      expect(mount.getByText("Message queued")).toBeTruthy();
      expect(mount.getByText("mac-mini:s-1")).toBeTruthy();
    });
    expect(contact()).toBe(1);
  });
});
