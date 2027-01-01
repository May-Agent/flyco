import { cleanup, fireEvent, render, within } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";
import type { MayWorkSection } from "../api/client";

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

const SERVER = (over: Record<string, unknown> = {}) => ({
  name: "build",
  target: "ci@builder.example:22",
  platform: { os: "Linux", arch: "x86_64" },
  attached: true,
  ...over,
});

const sshView = (revision: string, servers: unknown[] = [SERVER()]) => ({
  kind: "workspace",
  view: {
    kind: "ssh",
    sheet: { revision, profile: "prof-1", servers },
  },
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

describe("May SSH servers", () => {
  it("lists servers and only the confirmed attach sends the signed change", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string; change?: unknown };
      if (request.kind === "ssh") {
        return sshView(revision, [
          SERVER(),
          SERVER({ name: "gpu", target: "gpu.internal", attached: false }),
        ]);
      }
      if (request.kind === "change_ssh") {
        revision = "sig-2";
        return sshView(revision, [
          SERVER(),
          SERVER({ name: "gpu", target: "gpu.internal", attached: true }),
        ]);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("SSH");
    await vi.waitFor(() => expect(mount.getByText("build")).toBeTruthy());
    expect(mount.getByText("ci@builder.example:22")).toBeTruthy();
    expect(mount.getAllByText(/Platform Linux x86_64/).length).toBe(2);
    expect(mount.getByText("Attached to this profile")).toBeTruthy();
    expect(mount.getByText("Not attached")).toBeTruthy();

    // Arm on the second row, confirm, signed.
    click("Attach");
    await vi.waitFor(() =>
      expect(mount.getByText(/Confirm — Attach gpu/)).toBeTruthy(),
    );
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "change_ssh",
      );
      expect(changes).toHaveLength(1);
      const change = changes[0]!.request as {
        revision: string;
        profile: string;
        change: { kind: string; name: string; attached: boolean };
      };
      expect(change.revision).toBe("sig-1");
      expect(change.profile).toBe("prof-1");
      expect(change.change).toEqual({
        kind: "set_attached",
        name: "gpu",
        attached: true,
      });
    });
    // The post-write sheet lands — the row reports attached.
    await vi.waitFor(() =>
      expect(mount.getAllByText("Attached to this profile").length).toBe(2),
    );
  });

  it("arms cancel without sending, and the add form signs the typed fields", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "ssh") {
        return sshView(revision);
      }
      if (request.kind === "change_ssh") {
        revision = "sig-2";
        return sshView(revision, [
          SERVER(),
          SERVER({ name: "edge", target: "ops@edge.example:2222", attached: false }),
        ]);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("SSH");
    await vi.waitFor(() => expect(mount.getByText("build")).toBeTruthy());
    // Arm then cancel — nothing leaves.
    click("Remove");
    await vi.waitFor(() =>
      expect(mount.getByText(/Confirm — Remove build/)).toBeTruthy(),
    );
    click("Cancel");
    expect(mayCalls().filter(
      (c) => (c.request as { kind: string }).kind === "change_ssh",
    )).toHaveLength(0);
    // Add — the form's typed fields become the signed change.
    click("Add server");
    fireEvent.input(mount.getByLabelText("Server name"), {
      target: { value: "edge" },
    });
    fireEvent.input(mount.getByLabelText("SSH target"), {
      target: { value: "ops@edge.example:2222" },
    });
    click("Review");
    await vi.waitFor(() =>
      expect(mount.getByText(/Confirm — Probe and add edge/)).toBeTruthy(),
    );
    click("Confirm");
    await vi.waitFor(() => {
      const changes = mayCalls().filter(
        (c) => (c.request as { kind: string }).kind === "change_ssh",
      );
      expect(changes).toHaveLength(1);
      expect(
        (changes[0]!.request as { change: unknown }).change,
      ).toEqual({ kind: "add", name: "edge", target: "ops@edge.example:2222" });
    });
  });

  it("a profiles invalidation re-reads the sheet", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "ssh") {
        return sshView(revision);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const [event, setEvent] = createSignal<{
      type: "may_work_changed";
      section: MayWorkSection;
    } | null>(null);
    const mount = render(() => (
      <MayActions sessionId={SESSION} workSection={event()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("SSH");
    await vi.waitFor(() => expect(mount.getByText("build")).toBeTruthy());
    const reads = () =>
      mayCalls().filter((c) => (c.request as { kind: string }).kind === "ssh")
        .length;
    expect(reads()).toBe(1);
    setEvent({ type: "may_work_changed", section: "profiles" });
    await vi.waitFor(() => expect(reads()).toBe(2));
  });

  it("an armed write dies with the invalidation — it never sends", async () => {
    let revision = "sig-1";
    mockMay((body) => {
      const request = body.request as { kind: string };
      if (request.kind === "ssh") {
        return sshView(revision, [SERVER(), SERVER({ name: "gpu", target: "gpu.internal", attached: false })]);
      }
      return { kind: "refused", message: "unexpected" };
    });
    const [event, setEvent] = createSignal<{
      type: "may_work_changed";
      section: MayWorkSection;
    } | null>(null);
    const mount = render(() => (
      <MayActions sessionId={SESSION} workSection={event()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("SSH");
    await vi.waitFor(() => expect(mount.getByText("gpu")).toBeTruthy());
    const gpuRow = mount.container.querySelector('[data-server="gpu"]');
    fireEvent.click(
      within(gpuRow as HTMLElement).getByRole("button", { name: "Remove" }),
    );
    await vi.waitFor(() =>
      expect(mount.getByText(/Remove gpu from all profiles/)).toBeTruthy(),
    );
    // The invalidation drops the armed review and re-reads — no send.
    setEvent({ type: "may_work_changed", section: "profiles" });
    await vi.waitFor(() => expect(mount.getByText("gpu")).toBeTruthy());
    expect(
      mount.queryByText(/Remove gpu from all profiles/),
    ).toBeNull();
    expect(mayCalls().filter(
      (c) => (c.request as { kind: string }).kind === "change_ssh",
    )).toHaveLength(0);
  });

  it("a reply held across a disconnect never lands; the reconnect re-reads", async () => {
    let held: (() => void) | undefined;
    let revision = "sig-1";
    const answer = (body: Record<string, unknown>) => {
      const request = body.request as { kind: string };
      if (request.kind === "ssh") {
        return sshView(revision);
      }
      return { kind: "refused", message: "unexpected" };
    };
    const base = () => Promise.resolve(ok({ kind: "refused", message: "none" }));
    const [live, setLive] = createSignal(true);
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const body = JSON.parse(String(init?.body ?? "null"));
        // The first read is held until the test releases it.
        if (held === undefined) {
          return new Promise<Response>((resolve) => {
            held = () => resolve(ok(answer(body)));
          });
        }
        return Promise.resolve(ok(answer(body)));
      }
      return base();
    });
    const mount = render(() => (
      <MayActions sessionId={SESSION} relayLive={live()} machineUp={live()} />
    ));
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("SSH");
    // The read is in flight; drop the link, then answer late.
    await vi.waitFor(() => expect(held).toBeTruthy());
    setLive(false);
    held!();
    held = () => {};
    // The held reply is refused by generation — nothing mounts.
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(mount.queryByText("build")).toBeNull();
    // Reconnect — a fresh read issues and renders.
    const reads = () =>
      mayCalls().filter((c) => (c.request as { kind: string }).kind === "ssh")
        .length;
    setLive(true);
    await vi.waitFor(() => expect(reads()).toBeGreaterThanOrEqual(2));
    await vi.waitFor(() => expect(mount.getByText("build")).toBeTruthy());
    expect(revision).toBe("sig-1");
  });
});
