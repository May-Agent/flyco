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

const BOT = (over: Record<string, unknown> = {}) => ({
  target: "t-own",
  agentId: "agent-own",
  draft: { name: "Keeper", persona: "a persona", model: "flyco::a" },
  enabled: true,
  state: "idle",
  pendingInbox: 0,
  pendingApprovals: 2,
  activeDelegates: 0,
  ...over,
});

const APPROVAL = (over: Record<string, unknown> = {}) => ({
  kind: "approval",
  target: "req-1",
  gate: "unsafe",
  requester_kind: "delegate",
  requester_id: "worker-one",
  subject: "rm -rf scratch",
  reason: "cleanup",
  status: "pending_bot",
  note: null,
  ...over,
});

const botsView = (
  revision: string,
  sheet: Record<string, unknown> = {},
) => ({
  kind: "workspace",
  view: {
    kind: "bots",
    sheet: {
      revision,
      profile: "prof-1",
      models: ["flyco::a", "flyco::b"],
      bots: [BOT()],
      selected: null,
      entries: [],
      ...sheet,
    },
  },
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("May bots", () => {
  it("opens the asked selection and only the confirmed approve of the second row sends", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as {
        kind: string;
        selected?: { target: string; tab: string } | null;
      };
      if (request.kind === "bots") {
        const selected = request.selected ?? null;
        return botsView(revision, {
          selected,
          entries: selected?.tab === "approvals"
            ? [
                APPROVAL(),
                APPROVAL({
                  target: "req-2", gate: "ssh", subject: "push image",
                  status: "escalated",
                }),
              ]
            : [],
        });
      }
      if (request.kind === "change_bot") {
        revision = "sig-2";
        return botsView(revision, {
          selected: request.selected ?? null,
          entries: [APPROVAL({ status: "approved" })],
        });
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Bots");
    await vi.waitFor(() => expect(mount.getByText(/Keeper/)).toBeTruthy());
    // Open the bot — the request carries the typed selection.
    fireEvent.click(mount.getByRole("button", { name: /Keeper/ }));
    await vi.waitFor(() =>
      expect(mount.getByRole("tab", { name: "Approvals" })).toBeTruthy(),
    );
    const selects = mayCalls().filter((c) => {
      const request = c.request as { kind: string; selected?: { tab: string } | null };
      return request.kind === "bots" && request.selected != null;
    });
    expect((selects.at(-1)!.request as { selected: { tab: string } }).selected.tab)
      .toBe("messages");
    // Approvals tab — the POST asks for that tab, the rows arrive.
    fireEvent.click(mount.getByRole("tab", { name: "Approvals" }));
    await vi.waitFor(() => expect(mount.getByText("push image")).toBeTruthy());
    expect(
      (mayCalls().filter((c) => {
        const request = c.request as { kind: string; selected?: { tab: string } | null };
        return request.kind === "bots" && request.selected != null;
      }).at(-1)!.request as { selected: { target: string; tab: string } }).selected,
    ).toEqual({ target: "t-own", tab: "approvals" });
    // The card re-renders on each read — find the live row, wait for
    // it to be enabled, then click.
    const secondApprove = () => {
      const card = Array.from(
        mount.container.querySelectorAll('div[class*="card"]'),
      ).find((row) => row.textContent?.includes("push image"));
      return card
        ? within(card as HTMLElement).getByRole("button", { name: "Approve" })
        : null;
    };
    await vi.waitFor(() => {
      const button = secondApprove();
      expect(button).toBeTruthy();
      expect(button!.hasAttribute("disabled")).toBe(false);
    });
    fireEvent.click(secondApprove()!);
    await vi.waitFor(() => expect(mount.getByText("Confirm")).toBeTruthy());
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "change_bot",
      );
      expect(changes).toHaveLength(1);
      const change = (changes[0]!.request as {
        revision: string;
        change: { kind: string; target: string; approved: boolean };
      });
      expect(change.revision).toBe("sig-1");
      expect(change.change).toMatchObject({
        kind: "decide",
        target: "req-2",
        approved: true,
      });
    });
  });

  it("creates a disabled bot with the explicitly picked model", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "bots") return botsView("sig-1", { bots: [] });
      if (request.kind === "change_bot") return botsView("sig-2");
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Bots");
    await vi.waitFor(() => expect(mount.getByText(/No bots yet/)).toBeTruthy());
    click("New bot");
    fireEvent.input(mount.getByLabelText("Bot name"), { target: { value: "Scribe" } });
    fireEvent.change(mount.getByLabelText("Model"), { target: { value: "flyco::b" } });
    click("Create bot");
    await vi.waitFor(() => expect(mount.getByText("Confirm")).toBeTruthy());
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "change_bot",
      );
      expect(changes).toHaveLength(1);
      const change = (changes[0]!.request as {
        selected: null;
        change: { kind: string; draft: { name: string; model: string } };
      });
      expect(change.selected).toBeNull();
      expect(change.change.kind).toBe("create");
      expect(change.change.draft.name).toBe("Scribe");
      expect(change.change.draft.model).toBe("flyco::b");
    });
  });

  it("sends the composed message and only that", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string; selected?: unknown };
      if (request.kind === "bots") {
        return botsView("sig-1", {
          selected: request.selected ?? null,
        });
      }
      if (request.kind === "change_bot") return botsView("sig-2");
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Bots");
    await vi.waitFor(() => expect(mount.getByText(/Keeper/)).toBeTruthy());
    fireEvent.click(mount.getByRole("button", { name: /Keeper/ }));
    await vi.waitFor(() => expect(mount.getByLabelText("Message")).toBeTruthy());
    fireEvent.input(mount.getByLabelText("Message"), {
      target: { value: "watch the porch" },
    });
    click("Send message");
    await vi.waitFor(() => expect(mount.getByText("Confirm")).toBeTruthy());
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "change_bot",
      );
      expect(changes).toHaveLength(1);
      expect(
        (changes[0]!.request as { change: { kind: string; content: string } }).change,
      ).toEqual({ kind: "message", content: "watch the porch" });
    });
  });

  it("a bots invalidation re-reads the same selection and disarms", async () => {
    let revision = "sig-1";
    const [section, setSection] = createSignal<
      { type: "may_work_changed"; section: "bots" } | null
    >(null);
    mockMay((body) => {
      const request = body.request as { kind: string; selected?: unknown };
      if (request.kind === "bots") {
        return botsView(revision, { selected: request.selected ?? null });
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => (
      <MayActions sessionId={SESSION} workSection={section()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Bots");
    await vi.waitFor(() => expect(mount.getByText(/Keeper/)).toBeTruthy());
    fireEvent.click(mount.getByRole("button", { name: /Keeper/ }));
    await vi.waitFor(() => expect(mount.getByText("Remove")).toBeTruthy());
    // The bot is enabled — remove refuses to arm; disable first.
    click("Disable");
    await vi.waitFor(() => expect(mount.getByText("Confirm")).toBeTruthy());
    await vi.waitFor(() => expect(mount.getByText("Confirm")).toBeTruthy());
    // A bots section moving disarms and re-reads THE SAME selection.
    const before = mayCalls().filter(
      (c) => (c.request as { kind: string }).kind === "bots",
    ).length;
    revision = "sig-2";
    setSection({ type: "may_work_changed", section: "bots" });
    await vi.waitFor(() => {
      expect(mount.queryByText("Confirm")).toBeNull();
      expect(
        mayCalls().filter((c) => (c.request as { kind: string }).kind === "bots")
          .length,
      ).toBeGreaterThan(before);
    });
    const reads = mayCalls().filter((c) => {
      const request = c.request as { kind: string; selected?: { target: string } | null };
      return request.kind === "bots";
    });
    const last = reads.at(-1)!.request as { selected: { target: string } | null };
    expect(last.selected).toEqual({ target: "t-own", tab: "messages" });
    expect(mayCalls().filter(
      (c) => (c.request as { kind: string }).kind === "change_bot",
    )).toHaveLength(0);
  });

  it("a reply in flight at disconnect never lands", async () => {
    let resolveRead: ((body: Record<string, unknown>) => void) | undefined;
    const [live, setLive] = createSignal(true);
    mockMay((body) => {
      const request = body.request as { kind: string; selected?: unknown };
      if (request.kind === "bots") {
        return new Promise((resolve) => {
          resolveRead = resolve;
        });
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => (
      <MayActions sessionId={SESSION} machineUp relayLive={live()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Bots");
    await vi.waitFor(() => expect(resolveRead).toBeTruthy());
    const stale = resolveRead!;
    resolveRead = undefined;
    setLive(false);

    // The reconnect's fresh read lands first under a new name.
    setLive(true);
    await vi.waitFor(() => expect(resolveRead).toBeTruthy());
    resolveRead!(
      botsView("sig-2", {
        bots: [BOT({ draft: { name: "Fresh", persona: "p", model: "flyco::a" } })],
      }),
    );
    await vi.waitFor(() => expect(mount.getByText(/Fresh/)).toBeTruthy());

    // The stale read resolved after that never replaces the fresh
    // sheet — give the event loop a turn and the old name stays out.
    stale(
      botsView("sig-1", {
        bots: [BOT({ draft: { name: "Stale", persona: "p", model: "flyco::a" } })],
      }),
    );
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(mount.queryByText(/Stale/)).toBeNull();
    expect(mount.getByText(/Fresh/)).toBeTruthy();
  });
});
