import { cleanup, fireEvent, render } from "@solidjs/testing-library";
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

const TASK = (over: Record<string, unknown> = {}) => ({
  target: "target-1",
  draft: {
    name: "Nightly",
    trigger: { kind: "cron", expression: "0 3 * * *" },
    script: { kind: "inline", text: "echo hi" },
    timeout_secs: 300,
    needs_network: false,
  },
  enabled: true,
  approved: false,
  last_run_at: null,
  last_run_status: null,
  last_run_output: null,
  ...over,
});

const schedulesView = (revision: string, tasks = [TASK()], webhook: { target: string; path: string; public_url: string | null } | null = null) => ({
  kind: "workspace",
  view: { kind: "schedules", revision, profile: "prof-1", tasks, webhook },
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("May sleep", () => {
  const sleepView = (revision: string, asleep: boolean) => ({
    kind: "workspace",
    view: { kind: "sleep", revision, asleep, here: false, reminders: 0 },
  });

  it("reads the state and only the confirmed click sends a signed set_sleep", async () => {
    let asleep = false;
    mockMay((body) => {
      const request = body.request as { kind: string; asleep?: boolean };
      if (request.kind === "sleep") return sleepView("sig-1", asleep);
      if (request.kind === "set_sleep") {
        asleep = request.asleep === true;
        return sleepView("sig-2", asleep);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Sleep");
    await vi.waitFor(() => expect(mount.getByText(/Sleep is off/)).toBeTruthy());
    // The toggle needs a confirmation first — nothing wrote.
    click("Sleep", );
    expect(mayCalls().filter((c) => (c.request as { kind: string }).kind === "set_sleep")).toHaveLength(0);
    click("Confirm");
    await vi.waitFor(() => {
      const sets = mayCalls().filter((c) => (c.request as { kind: string }).kind === "set_sleep");
      expect(sets).toHaveLength(1);
      expect((sets[0]!.request as { revision: string }).revision).toBe("sig-1");
      expect((sets[0]!.request as { asleep: boolean }).asleep).toBe(true);
    });
    await vi.waitFor(() => expect(mount.getByText(/Sleep is on/)).toBeTruthy());
  });
});

describe("May scheduled tasks", () => {
  it("creates with the exact draft and never posts unconfirmed", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "schedules") return schedulesView(revision);
      if (request.kind === "change_schedule") {
        revision = "sig-2";
        return schedulesView(revision);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("New task");
    fireEvent.input(mount.getByLabelText("Name"), { target: { value: "Hourly" } });
    fireEvent.change(mount.getByLabelText("Trigger"), { target: { value: "cron" } });
    fireEvent.input(mount.getByLabelText("Cron expression"), { target: { value: "15 * * * *" } });
    fireEvent.input(mount.getByLabelText("Script text"), { target: { value: "backup" } });
    click("Create");
    await vi.waitFor(() => {
      const changes = mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule");
      expect(changes).toHaveLength(1);
      const change = (changes[0]!.request as { change: { kind: string; draft: Record<string, unknown> } }).change;
      expect(change.kind).toBe("create");
      expect(change.draft.name).toBe("Hourly");
      expect(change.draft.trigger).toEqual({ kind: "cron", expression: "15 * * * *" });
      expect(change.draft.script).toEqual({ kind: "inline", text: "backup" });
      expect(change.draft.timeout_secs).toBe(300);
      expect((changes[0]!.request as { revision: string }).revision).toBe("sig-1");
    });
  });

  it("an armed approve dies on disconnect and the new sheet needs a fresh arm", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "schedules") return schedulesView(revision);
      if (request.kind === "change_schedule") {
        revision = "sig-2";
        return schedulesView(revision, [TASK({ approved: true })]);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const [live, setLive] = createSignal(true);
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("Approve");
    // Disconnect drops the armed confirm and the sheet.
    setLive(false);
    await vi.waitFor(() => expect(mount.queryByText("Confirm")).toBeNull());
    // Reconnect re-reads with a NEW revision — the old click was never sent.
    revision = "sig-2";
    setLive(true);
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    expect(mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule")).toHaveLength(0);
    // Arming on the NEW sheet and confirming sends the new revision.
    click("Approve");
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule");
      expect(changes).toHaveLength(1);
      expect((changes[0]!.request as { revision: string }).revision).toBe(revision);
      expect((changes[0]!.request as { change: { kind: string } }).change.kind).toBe("approve");
    });
  });

  it("reveals a webhook only on explicit request and hides it again", async () => {
    const webhookTask = TASK({
      draft: {
        name: "Hook",
        trigger: { kind: "webhook", signature: { secret: "SIGNING_KEY", header: "x-sig" } },
        script: { kind: "inline", text: "deploy" },
        timeout_secs: 60,
        needs_network: true,
      },
      approved: true,
    });
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "reveal_webhook") {
        return schedulesView("sig-1", [webhookTask], {
          target: "target-1",
          path: "/api/tasks/webhook/tok",
          public_url: "https://hook.example/tok",
        });
      }
      return schedulesView("sig-1", [webhookTask]);
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Hook/)).toBeTruthy());
    // The listing itself never carries the address.
    expect(mount.container.textContent).not.toContain("hook.example");
    click("Reveal webhook");
    click("Confirm");
    await vi.waitFor(() => {
      const reveals = mayCalls().filter((c) => (c.request as { kind: string }).kind === "reveal_webhook");
      expect(reveals).toHaveLength(1);
      expect((reveals[0]!.request as { target: string }).target).toBe("target-1");
      expect((reveals[0]!.request as { revision: string }).revision).toBe("sig-1");
    });
    await vi.waitFor(() => expect(mount.getByText(/hook\.example\/tok/)).toBeTruthy());
    click("Hide webhook");
    expect(mount.container.textContent).not.toContain("hook.example");
  });

  it("a lone signature field never saves — both or neither", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "schedules") return schedulesView("sig-1");
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("New task");
    fireEvent.input(mount.getByLabelText("Name"), { target: { value: "Hook" } });
    fireEvent.change(mount.getByLabelText("Trigger"), { target: { value: "webhook" } });
    fireEvent.input(mount.getByLabelText("Signature secret name"), { target: { value: "ONLY_SECRET" } });
    fireEvent.input(mount.getByLabelText("Script text"), { target: { value: "run" } });
    click("Create");
    // Refused client-side — no change_schedule left.
    expect(mount.getByText(/both empty/)).toBeTruthy();
    expect(mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule")).toHaveLength(0);
    // Both fields filled → the signature travels as names only.
    fireEvent.input(mount.getByLabelText("Signature header"), { target: { value: "X-Sig" } });
    click("Create");
    await vi.waitFor(() => {
      const changes = mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule");
      expect(changes).toHaveLength(1);
      const trigger = (changes[0]!.request as { change: { draft: { trigger: Record<string, unknown> } } })
        .change.draft.trigger;
      expect(trigger).toEqual({
        kind: "webhook",
        signature: { secret: "ONLY_SECRET", header: "X-Sig" },
      });
    });
  });

  it("an approved edit reviews frozen, then sends the exact change", async () => {
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "schedules") {
        return schedulesView("sig-1", [
          {
            ...TASK(),
            approved: true,
            draft: {
              ...TASK().draft,
              trigger: { kind: "cron", expression: "0 3 * * *" },
              script: { kind: "inline", text: "echo one\necho two" },
            },
          },
        ]);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("Edit");
    // Change the cron then save — the first click arms the review, no write.
    fireEvent.input(mount.getByLabelText("Cron expression"), { target: { value: "15 4 * * *" } });
    click("Save");
    expect(mount.getByText(/approved task/)).toBeTruthy();
    expect(mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule")).toHaveLength(0);
    // The frozen form takes no input — its fieldset is disabled.
    const fieldset = mount.container.querySelector("fieldset");
    expect(fieldset?.disabled).toBe(true);
    // Second click sends the exact new cron and the original multiline script.
    click("Confirm changes");
    await vi.waitFor(() => {
      const changes = mayCalls().filter((c) => (c.request as { kind: string }).kind === "change_schedule");
      expect(changes).toHaveLength(1);
      const change = (changes[0]!.request as { change: Record<string, unknown> }).change;
      expect(change.kind).toBe("edit");
      expect(change.time).toBe("15 4 * * *");
      expect(change.script).toEqual({ kind: "inline", text: "echo one\necho two" });
    });
  });

  it("a disconnect before a delayed reveal lands no token after reconnect", async () => {
    let resolveReveal: ((v: Record<string, unknown>) => void) | undefined;
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "schedules") {
        return schedulesView("sig-1", [
          TASK({ draft: { ...TASK().draft, trigger: { kind: "webhook" } } }),
        ]);
      }
      if (request.kind === "reveal_webhook") {
        return new Promise((resolve) => {
          resolveReveal = resolve;
        });
      }
      return { kind: "refused", message: "unexpected" };
    });
    const [live, setLive] = createSignal(true);
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => {
      const calls = mayCalls();
      expect(calls.map((c) => (c.request as { kind: string }).kind)).toContain("schedules");
    });
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("Reveal webhook");
    click("Confirm");
    await vi.waitFor(() => expect(resolveReveal).toBeTypeOf("function"));
    // The reveal is in flight; the link dies before it answers.
    setLive(false);
    await new Promise((resolve) => setTimeout(resolve, 0));
    setLive(true);
    resolveReveal?.({
      kind: "workspace",
      view: { ...schedulesView("sig-1").view, webhook: { target: "target-1", path: "/api/tasks/webhook/leaked", public_url: "https://hook.example/leaked" } },
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(mount.container.textContent ?? "").not.toContain("leaked");
  });

  it("a profiles event while a reveal is pending drops its token", async () => {
    let resolveReveal: ((v: Record<string, unknown>) => void) | undefined;
    let resolveRefresh: ((v: Record<string, unknown>) => void) | undefined;
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "reveal_webhook") {
        return new Promise((resolve) => {
          resolveReveal = resolve;
        });
      }
      if (request.kind === "schedules" && mayCalls().length > 1) {
        return new Promise((resolve) => {
          resolveRefresh = resolve;
        });
      }
      return schedulesView("sig-1", [
        TASK({ draft: { ...TASK().draft, trigger: { kind: "webhook" } } }),
      ]);
    });
    const [events, setEvents] = createSignal<{ type: "may_work_changed"; section: "profiles" } | null>(null);
    const mount = render(() => (
      <MayActions sessionId={SESSION} workSection={events()} />
    ));
    const click = (name: string | RegExp) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Scheduled tasks");
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    click("Reveal webhook");
    click("Confirm");
    await vi.waitFor(() => expect(resolveReveal).toBeTypeOf("function"));
    // The room's truth landed mid-flight — the reveal's reply dies on
    // arrival and the trailing refresh carries the safe view.
    setEvents({ type: "may_work_changed", section: "profiles" });
    await new Promise((resolve) => setTimeout(resolve, 0));
    resolveReveal?.({
      kind: "workspace",
      view: { ...schedulesView("sig-2").view, webhook: { target: "target-1", path: "/api/tasks/webhook/leaked", public_url: "https://hook.example/leaked" } },
    });
    await vi.waitFor(() => expect(resolveRefresh).toBeTypeOf("function"));
    expect(mount.container.textContent).not.toContain("leaked");
    resolveRefresh?.(schedulesView("sig-3", [
      TASK({ draft: { ...TASK().draft, trigger: { kind: "webhook" } } }),
    ]));
    await vi.waitFor(() => expect(mount.getByText(/Nightly/)).toBeTruthy());
    expect(mount.container.textContent ?? "").not.toContain("leaked");
  });
});
