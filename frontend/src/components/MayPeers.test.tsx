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
