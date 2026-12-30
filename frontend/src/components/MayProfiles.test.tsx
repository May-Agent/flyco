import { cleanup, fireEvent, render } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { MayAccess, MayDiagnostics, MaySettings, MayWorkspaceRequest } from "../api/client";
import { base64Encode, readBlob } from "../lib/blobs";
import MayActions from "./MayActions";

const SESSION = "0190e8c6-0000-7000-8000-000000000001";

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function pendingReply<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((release) => { resolve = release; });
  return { promise, resolve };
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

function profilesView(over: Record<string, unknown> = {}) {
  return {
    revision: "rev-1",
    selected: "prof-1",
    current: "prof-1",
    profiles: [
      {
        id: "prof-1",
        name: "Daily",
        icon: "🏠",
        slug: "daily",
        environment: "local",
        locationAware: false,
        pinnedLimit: 10,
        sortOrder: 0,
      },
      {
        id: "prof-2",
        name: "Other",
        icon: null,
        slug: null,
        environment: "local",
        locationAware: true,
        pinnedLimit: 10,
        sortOrder: 1,
      },
    ],
    folders: [{ id: "fold-1", name: "reviews", sortOrder: 0 }],
    session: { title: "live", pinned: false, archived: false, folderId: null },
    ...over,
  };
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

async function openProfiles() {
  const mount = openPanel();
  await mount.findByText("Daily");
  return mount;
}

function openPanel() {
  const mount = render(() => <MayActions sessionId={SESSION} />);
  fireEvent.click(mount.getByRole("button", { name: "May" }));
  fireEvent.click(mount.getByRole("button", { name: "Profiles" }));
  return mount;
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("May secrets", () => {
  const global = { name: "TOKEN", scope: "global" };
  const session = { name: "TOKEN", scope: "session" };
  const listing = (revision: string, entries = [global]) => ({
    kind: "workspace", view: { kind: "secrets", revision, entries },
  });

  it("masks drafts, never rebases them across reconnect and drops a refused value", async () => {
    const [live, setLive] = createSignal(true);
    let revision = "first";
    mockMay((body) => (body.request as MayWorkspaceRequest).kind === "secrets"
      ? listing(revision) : { kind: "refused", message: "Secret changed" });
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Secrets");
    await vi.waitFor(() => expect(mount.getByText("Replace")).toBeEnabled());
    click("Replace");
    expect(mount.getByLabelText("Scope")).toHaveValue("global");
    const value = mount.getByLabelText("Value");
    expect(value).toHaveAttribute("type", "password");
    expect(value).toHaveValue("");
    fireEvent.input(value, { target: { value: "private-value" } });
    click("Review");

    // The disconnect drops the whole secrets view — the armed review,
    // the typed value and the listing are gone; nothing new is asked.
    setLive(false);
    expect(mount.queryByLabelText("Value")).toBeNull();
    expect(mount.queryByRole("button", { name: "Replace Global TOKEN" })).toBeNull();
    expect(mount.container.textContent).not.toContain("private-value");

    // The reconnect re-reads — the fresh listing carries a new
    // revision, never the interrupted one's.
    revision = "second";
    setLive(true);
    await vi.waitFor(() => expect(mount.getByText("Replace")).toBeEnabled());
    click("Replace");
    const retyped = mount.getByLabelText("Value");
    expect(retyped).toHaveValue("");
    fireEvent.input(retyped, { target: { value: "private-value" } });
    click("Review");
    click("Replace Global TOKEN");
    await mount.findByText("Secret changed");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "save_secret", revision: "second", target: global, replace: true, value: "private-value",
    } });
    expect(mount.queryByLabelText("Value")).toBeNull();
    await vi.waitFor(() => expect(mount.getByText("Replace")).toBeEnabled());
    click("Replace");
    expect(mount.getByLabelText("Value")).toHaveValue("");
    click("Cancel");
    expect(mayCalls()).toHaveLength(3);
  });

  it("adds a session override, cancels a removal and deletes only the selected scope", async () => {
    mockMay((body) => {
      const request = body.request as MayWorkspaceRequest;
      if (request.kind === "secrets") return listing("one");
      return request.kind === "save_secret" ? listing("two", [session, global]) : listing("three");
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Secrets");
    await vi.waitFor(() => expect(mount.getByText("New secret")).toBeEnabled());
    click("New secret");
    fireEvent.input(mount.getByLabelText("Name"), { target: { value: "INVALID NAME" } });
    fireEvent.input(mount.getByLabelText("Value"), { target: { value: "override" } });
    expect(mount.getByText("Review")).toBeDisabled();
    fireEvent.input(mount.getByLabelText("Name"), { target: { value: "TOKEN" } });
    click("Review");
    click("Add Session TOKEN");
    await mount.findByText("Session");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "save_secret", revision: "one", target: session, replace: false, value: "override",
    } });
    const remove = () => fireEvent.click(mount.getAllByText("Remove")[0]!);
    await vi.waitFor(() => expect(mount.getAllByText("Remove")[0]).toBeEnabled());
    remove();
    click("Cancel");
    expect(mayCalls()).toHaveLength(2);
    remove();
    click("Remove Session TOKEN");
    await vi.waitFor(() => expect(mount.queryByText("Session")).toBeNull());
    expect(mount.getByText("Global")).toBeInTheDocument();
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "remove_secret", revision: "two", target: session,
    } });
  });

  it("discards an unsaved value when the May panel closes", async () => {
    mockMay(() => listing("first", []));
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    for (let i = 0; i < 2; i++) {
      click("May");
      click("Secrets");
      await vi.waitFor(() => expect(mount.getByText("New secret")).toBeEnabled());
      click("New secret");
      expect(mount.getByLabelText("Value")).toHaveValue("");
      fireEvent.input(mount.getByLabelText("Value"), { target: { value: "unsaved" } });
      click("May");
      expect(mount.queryByLabelText("Value")).toBeNull();
    }
    expect(mayCalls()).toEqual(Array(2).fill({ action: "workspace", request: { kind: "secrets" } }));
  });
});

describe("May project access", () => {
  const launch: MayAccess = {
    profile: "Daily", repo: null, checkouts: ["app"], choices: ["read-only", "read-write"],
    saved: false, inherited: false, writable: false, level: "read-only", revision: "root",
  };
  const project: MayAccess = {
    ...launch, repo: "app", forge: "github.com/example/app", saved: true,
    level: "local-branch", choices: ["full", "prs-only", "local-branch", "local"], revision: "first",
  };
  const reply = (access: MayAccess) => ({ kind: "workspace", view: { kind: "access", access } });

  it("uses the registered checkout, cancels confirmation on reconnect and saves only its fresh revision", async () => {
    const [live, setLive] = createSignal(true);
    let reads = 0;
    mockMay((body) => {
      const request = body.request as MayWorkspaceRequest;
      if (request.kind === "access") {
        if (!request.repo) return reply(launch);
        return reply({ ...project, revision: ++reads === 1 ? "first" : "next" });
      }
      if (request.kind !== "save_access") throw Error("unexpected request");
      return reply({ ...project, level: request.level, revision: "saved", writable: true });
    });
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Project access");
    const select = await mount.findByRole("combobox", { name: "Project" });
    await vi.waitFor(() => expect(select).toBeEnabled());
    expect(mayCalls()).toEqual([{ action: "workspace", request: { kind: "access", repo: null } }]);
    expect(mount.queryByText("Direct checkout writes")).toBeNull();
    fireEvent.change(select, { target: { value: "app" } });
    await mount.findByText("github.com/example/app");
    await vi.waitFor(() => expect(mount.getByText("Direct checkout writes")).toBeEnabled());
    click("Direct checkout writes");
    click("Cancel");
    expect(mayCalls()).toHaveLength(2);
    click("Direct checkout writes");
    setLive(false);
    setLive(true);
    await vi.waitFor(() => expect(mount.getByText("Refresh")).toBeEnabled());
    expect(mount.queryByText(/^Save:/)).toBeNull();
    expect(mount.getByRole("combobox")).toHaveValue("app");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: { kind: "access", repo: "app" } });
    click("Direct checkout writes");
    click("Save: Direct checkout writes");
    await mount.findByText("Direct writes allowed");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "save_access", repo: "app", revision: "next", level: "local",
    } });
  });

  it("keeps the loaded grant after a refused switch and never rebases a confirmation", async () => {
    mockMay((body) => {
      const request = body.request as MayWorkspaceRequest;
      if (request.kind === "access" && request.repo == null) return reply(launch);
      return { kind: "refused", message: "Checkout changed" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Project access");
    const select = await mount.findByRole("combobox");
    await vi.waitFor(() => expect(select).toBeEnabled());
    click("Read and write");
    fireEvent.change(select, { target: { value: "app" } });
    await mount.findByText("Checkout changed");
    expect(select).toHaveValue("");
    expect(mount.queryByText(/^Save:/)).toBeNull();
    expect(mayCalls()).toHaveLength(2);
  });
});

describe("May diagnostics", () => {
  const snapshot: MayDiagnostics = {
    report: {
      capturedAt: 123, wireVersion: 30,
      health: { ok: true, build: "1:2:3:4", indexFailed: true, pending: 5 },
      network: { allowed: 1, denied: 1 },
      requests: { count: 1, failed: 1, averageMs: 128, promptTokens: 0 },
      notifications: { pending: 0, delivered: 0, failed: 0 },
    },
    requests: [{ model: "test-model", timestamp: "2026-01-01T00:00:00Z", elapsedMs: 128, keepWarm: true, ok: false }],
    notifications: [],
    network: [
      { domain: "private.test", source: "chat", port: 443, allowed: false, timestamp: "2026-01-01T00:00:00Z" },
      { domain: "public.test", source: "chat", port: 80, allowed: true, timestamp: "2026-01-01T00:00:00Z" },
    ],
  };
  const reply = { kind: "workspace", view: { kind: "diagnostics", snapshot } };

  it("filters locally, keeps the active view across a reconnect and downloads only the report", async () => {
    const [live, setLive] = createSignal(true);
    const held = pendingReply<Record<string, unknown>>();
    let reads = 0;
    mockMay(() => ++reads === 1 ? reply : held.promise);
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Diagnostics");
    await mount.findByText("Healthy");
    await vi.waitFor(() => expect(mount.getByText("Refresh")).toBeEnabled());
    click("Requests");
    expect(mount.getByText("Cache refresh")).toBeInTheDocument();
    click("Successful");
    expect(mount.getByText("No matching activity")).toBeInTheDocument();
    click("Network");
    click("Denied");
    expect(mount.getByText(/private\.test:443/)).toBeInTheDocument();
    expect(mount.queryByText(/public\.test/)).toBeNull();
    expect(mayCalls()).toEqual([{ action: "workspace", request: { kind: "diagnostics" } }]);
    setLive(false);
    setLive(true);
    expect(mount.getByText("Refresh")).toBeDisabled();
    held.resolve({ kind: "workspace", view: { kind: "diagnostics", snapshot: {
      ...snapshot, network: snapshot.network!.map((row) => ({ ...row, domain: `new.${row.domain}` })),
    } } });
    await mount.findByText(/new\.private\.test/);
    expect(mount.queryByText(/public\.test/)).toBeNull();
    await vi.waitFor(() => expect(mount.getByText("Save summary")).toBeEnabled());
    const create = vi.fn((_value: Blob) => "blob:report");
    const revoke = vi.fn();
    const descriptors = Object.getOwnPropertyDescriptors(URL);
    Object.assign(URL, { createObjectURL: create, revokeObjectURL: revoke });
    const save = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    try {
      click("Save summary");
      expect(save).toHaveBeenCalledOnce();
      expect(revoke).toHaveBeenCalledWith("blob:report");
      const bytes = await readBlob(create.mock.calls[0]![0]);
      expect(JSON.parse(new TextDecoder().decode(bytes))).toEqual(snapshot.report);
    } finally {
      Reflect.deleteProperty(URL, "createObjectURL");
      Reflect.deleteProperty(URL, "revokeObjectURL");
      Object.defineProperties(URL, descriptors);
    }
    expect(mayCalls()).toHaveLength(2);
  });

  it("distinguishes empty and unavailable feeds and refuses a late reply after dismissal", async () => {
    const held = pendingReply<Record<string, unknown>>();
    let reads = 0;
    mockMay(() => ++reads === 1 ? { kind: "workspace", view: { kind: "diagnostics",
      snapshot: { ...snapshot, network: null, report: { ...snapshot.report, network: null } },
    } } : held.promise);
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Diagnostics");
    await mount.findByText("Healthy");
    click("Network");
    expect(mount.getByText("Unavailable")).toBeInTheDocument();
    click("Notifications");
    expect(mount.getByText("No matching activity")).toBeInTheDocument();
    await vi.waitFor(() => expect(mount.getByText("Refresh")).toBeEnabled());
    click("Refresh");
    click("May");
    held.resolve(reply);
    await held.promise;
    click("May");
    expect(mount.queryByText("Healthy")).toBeNull();
    expect(mount.queryByText(/private\.test/)).toBeNull();
    expect(mayCalls()).toHaveLength(2);
  });
});

describe("MayProfiles", () => {
  it("renders HTML artifacts in an inert frame without navigation or active content", async () => {
    const source = `<meta http-equiv="refresh" content="0;url=https://example.org">
      <h1>Report</h1><script>alert(1)</script><a href="https://example.org">Exit</a>
      <iframe src="https://example.org"></iframe><p onclick="alert(1)">Text</p>`;
    const descriptor = Object.getOwnPropertyDescriptors(URL);
    const revoke = vi.fn();
    Object.assign(URL, { createObjectURL: () => "blob:private", revokeObjectURL: revoke });
    try {
      mockMay((body) => {
        const request = body.request as MayWorkspaceRequest;
        if (request.kind === "library") return { kind: "workspace", view: {
          kind: "library", directory: request.directory, more: false,
          entries: [{ kind: "file", name: "report.html", size: source.length, revision: "r1" }],
        } };
        if (request.kind !== "read_file") throw Error("unexpected request");
        return { kind: "workspace", view: { kind: "file", target: request.target, bytes: btoa(source) } };
      });
      const mount = render(() => <MayActions sessionId={SESSION} />);
      fireEvent.click(mount.getByText("May"));
      fireEvent.click(mount.getByText("Library"));
      await vi.waitFor(() => expect(mount.getByText("report.html").closest("button")).toBeEnabled());
      fireEvent.click(mount.getByText("report.html"));
      const preview = await mount.findByTitle("Artifact preview");
      expect(preview).toHaveAttribute("sandbox", "");
      const html = preview.getAttribute("srcdoc");
      expect(html).toContain("default-src 'none'");
      expect(html).toContain("<h1>Report</h1>");
      expect(html).not.toMatch(/<script|<iframe|onclick|refresh|example\.org/i);
      expect(mount.queryByRole("heading", { name: "Report" })).toBeNull();
      fireEvent.click(mount.getByText("May"));
      expect(revoke).toHaveBeenCalledWith("blob:private");
    } finally {
      cleanup();
      Reflect.deleteProperty(URL, "createObjectURL");
      Reflect.deleteProperty(URL, "revokeObjectURL");
      Object.defineProperties(URL, descriptor);
    }
  });

  it("browses nested session artifacts, assembles only requested bytes and revokes the download on Back", async () => {
    const [live, setLive] = createSignal(true);
    const data = new TextEncoder().encode("café");
    const create = vi.fn((_content: Blob) => "blob:private");
    const revoke = vi.fn();
    const descriptor = Object.getOwnPropertyDescriptors(URL);
    Object.assign(URL, { createObjectURL: create, revokeObjectURL: revoke });
    try {
      mockMay((body) => {
        const request = body.request as MayWorkspaceRequest;
        if (request.kind === "library") {
          const { directory } = request;
          const entries = directory.root === "files" ? [] : directory.path === ""
            ? [{ kind: "directory", name: "report" }]
            : [{ kind: "file", name: "private.txt", size: data.length, revision: "first" }];
          return { kind: "workspace", view: { kind: "library", directory, entries, more: false } };
        }
        if (request.kind !== "read_file") throw Error("unexpected request");
        return { kind: "workspace", view: { kind: "file", target: request.target,
          bytes: base64Encode(request.target.offset === 0 ? data.slice(0, 4) : data.slice(4)) } };
      });
      const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
      const click = async (name: string | RegExp) => {
        const button = await mount.findByRole("button", { name });
        await vi.waitFor(() => expect(button).toBeEnabled());
        fireEvent.click(button);
      };
      await click("May");
      await click("Library");
      await mount.findByText("No items in this directory");
      await click("Artifacts");
      await click("report");
      await click(/private\.txt/);
      await mount.findByText("caf");
      expect(create).not.toHaveBeenCalled();
      setLive(false);
      setLive(true);
      expect(mayCalls()).toHaveLength(4);
      await click("Load more");
      await mount.findByText("café");
      expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: { kind: "read_file", target: {
        directory: { root: "artifacts", path: "report", page: 0 }, revision: "first", size: 5, offset: 4, name: "private.txt",
      } } });
      expect(mount.getByRole("link", { name: "Download" })).toHaveAttribute("download", "private.txt");
      expect(Array.from(new Uint8Array(await readBlob(create.mock.calls[0]![0])))).toEqual(Array.from(data));
      await click("Back");
      expect(revoke).toHaveBeenCalledWith("blob:private");
      expect(mayCalls()).toHaveLength(5);
      await click("Back");
      await mount.findByText("report");
      expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: { kind: "library",
        directory: { root: "artifacts", path: "", page: 0 } } });
    } finally {
      cleanup();
      Reflect.deleteProperty(URL, "createObjectURL");
      Reflect.deleteProperty(URL, "revokeObjectURL");
      Object.defineProperties(URL, descriptor);
    }
  });

  it("keeps a file refusal on its page and never attaches a different revision to the preview", async () => {
    let reads = 0;
    mockMay((body) => {
      const request = body.request as MayWorkspaceRequest;
      if (request.kind === "library") return { kind: "workspace", view: {
        kind: "library", directory: request.directory, more: request.directory.page === 0,
        entries: [{ kind: "file", name: "log.txt", size: 5, revision: "old" }],
      } };
      if (request.kind !== "read_file") throw Error("unexpected request");
      if (++reads === 1) return { kind: "refused", message: "File changed" };
      return { kind: "workspace", view: { kind: "file", target: { ...request.target, revision: "new" }, bytes: btoa("other") } };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = async (name: string) => {
      await vi.waitFor(() => expect(mount.getByText(name).closest("button")).toBeEnabled());
      fireEvent.click(mount.getByText(name));
    };
    await click("May");
    await click("Library");
    await click("Outputs");
    await click("Next");
    await mount.findByText("Page 2");
    await click("log.txt");
    await mount.findByText("File changed");
    await click("log.txt");
    await mount.findByText(/File changed or incomplete/);
    expect(mount.queryByText("other")).toBeNull();
    expect(mount.queryByRole("link", { name: "Download" })).toBeNull();
    expect(mayCalls().at(-1)).toMatchObject({ request: { target: { directory: { root: "outputs", page: 1 } } } });
  });

  it("saves only edited home settings and preserves a refused draft through reconnect", async () => {
    const [live, setLive] = createSignal(true);
    const original: MaySettings = {
      maxIterations: 0,
      preferences: {
        warnOnModelChange: true, showDecodeSpeed: false, showTokenUsage: true,
        toolDescriptionMode: "pattern_only", networkPolicyMode: "restricted", networkPolicyHosts: [],
      },
      sandbox: { commandPriority: "normal", jobPoolSize: null },
      suggestions: { enabled: true }, sessions: { recentHours: 48 },
      recap: { auto: true, idleMinutes: 30 }, appearance: { font: "Mono", theme: "system" },
    };
    const saved = pendingReply<Record<string, unknown>>();
    const view = { kind: "settings", provider: "xai", revision: "first", settings: original };
    mockMay((body) => {
      if (body.action === "profiles") return { kind: "profiles", view: profilesView() };
      const request = body.request as MayWorkspaceRequest;
      return request.kind === "settings" ? { kind: "workspace", view } : saved.promise;
    });
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Profiles");
    await vi.waitFor(() => expect(mount.getByText("Settings")).toBeEnabled());
    click("Settings");
    await vi.waitFor(() => expect(mount.getByLabelText("Parallel jobs")).toBeEnabled());
    expect(mount.getByText("Grok")).toBeInTheDocument();
    expect(mount.getByRole("link", { name: "Provider sign-in" })).toHaveAttribute("href", "/settings/models");
    const jobs = mount.getByLabelText("Parallel jobs");
    const hosts = mount.getByLabelText(/Host patterns/);
    expect(mount.getByText("Save settings")).toBeDisabled();
    fireEvent.input(jobs, { target: { value: "0" } });
    expect(mount.getByText("Save settings")).toBeDisabled();
    fireEvent.input(jobs, { target: { value: "4" } });
    fireEvent.change(mount.getByLabelText("Access"), { target: { value: "allow_list" } });
    fireEvent.input(hosts, { target: { value: "private.test\n*.work.test" } });
    fireEvent.click(mount.getByLabelText("Automatic recaps"));
    fireEvent.blur(hosts);
    setLive(false);
    setLive(true);
    expect(mayCalls()).toHaveLength(2);
    expect(hosts).toHaveValue("private.test\n*.work.test");
    click("Save settings");
    expect(hosts).toBeDisabled();
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace", request: { kind: "save_settings", revision: "first", settings: {
        ...original, sandbox: { ...original.sandbox, jobPoolSize: 4 }, recap: { ...original.recap, auto: false },
        preferences: { ...original.preferences, networkPolicyMode: "allow_list", networkPolicyHosts: ["private.test", "*.work.test"] },
      } },
    });
    saved.resolve({ kind: "refused", message: "Settings changed" });
    await mount.findByText("Settings changed");
    expect(hosts).toHaveValue("private.test\n*.work.test");
    await vi.waitFor(() => expect(mount.getByText("Discard & reload")).toBeEnabled());
    click("Discard & reload");
    await vi.waitFor(() => expect(mount.getByLabelText(/Host patterns/)).toHaveValue(""));
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: { kind: "settings" } });
  });

  it("reconnects only an available mounted server and shows the authoritative tool count", async () => {
    mockMay((body) => {
      if (body.action === "profiles") return { kind: "profiles", view: profilesView() };
      const request = body.request as MayWorkspaceRequest;
      return { kind: "workspace", view: { kind: "mcp", revision: "mount", servers: [
        { name: "flyco", status: request.kind === "reconnect_mcp"
          ? { state: "connected", tool_count: 3 } : { state: "error" } },
        { name: "changed", status: { state: "unavailable" } },
      ] } };
    });
    const mount = await openProfiles();
    await vi.waitFor(() => expect(mount.getByText("MCP servers")).toBeEnabled());
    fireEvent.click(mount.getByText("MCP servers"));
    await vi.waitFor(() => expect(mount.getByText("Reconnect flyco")).toBeEnabled());
    expect(mount.getByText("Reconnect changed")).toBeDisabled();
    expect(mount.getByText("Manage registry")).toHaveAttribute("href", "/settings/tools");
    fireEvent.click(mount.getByText("Reconnect flyco"));
    await mount.findByText("3 tools");
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace", request: { kind: "reconnect_mcp", name: "flyco", revision: "mount" },
    });
  });

  it("keeps the ACP command and selected model across choices, then disarms disconnect on refresh", async () => {
    let connected = false;
    mockMay((body) => {
      if (body.action === "profiles") return { kind: "profiles", view: profilesView() };
      const request = body.request as MayWorkspaceRequest;
      if (request.kind === "connect_acp") {
        if (!request.draft.model) return { kind: "acp_choice", choice: { code: "model_required", valid: ["small", "large"] } };
        if (!request.draft.mode) return { kind: "acp_choice", choice: { code: "mode_required", valid: ["review"] } };
        connected = true;
      }
      if (request.kind === "disconnect_acp") connected = false;
      return { kind: "workspace", view: { kind: "acp", revision: connected ? "saved" : "empty",
        connected: connected ? [{ name: "agent", model: "large", mode: "review" }] : [],
        detected: [{ name: "Example", command: "agent", args: ["arg with spaces"], version: "1", connectedAs: connected ? "agent" : null }],
      } };
    });
    const mount = await openProfiles();
    const click = async (label: string) => {
      await vi.waitFor(() => expect(mount.getByText(label)).toBeEnabled());
      fireEvent.click(mount.getByText(label));
    };
    await click("ACP agents");
    await click("Set up Example");
    expect(mount.getByLabelText("Argument 1")).toHaveValue("arg with spaces");
    await click("Connect agent");
    await click("large");
    await click("review");
    await mount.findByText("Mode: review");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "connect_acp", revision: "empty",
      draft: { name: "agent", command: "agent", args: ["arg with spaces"], model: "large", mode: "review" },
    } });
    await click("Disconnect agent");
    expect(mount.getByText("Confirm disconnect agent")).toBeInTheDocument();
    await click("Refresh");
    await vi.waitFor(() => expect(mount.queryByText("Confirm disconnect agent")).toBeNull());
    await click("Disconnect agent");
    await click("Confirm disconnect agent");
    await mount.findByText("No connected agents");
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: {
      kind: "disconnect_acp", name: "agent", revision: "saved",
    } });
  });

  it("drops an ACP choice when the custom command changes or the popover closes", async () => {
    mockMay((body) => {
      if (body.action === "profiles") return { kind: "profiles", view: profilesView() };
      if ((body.request as MayWorkspaceRequest).kind === "acp") {
        return { kind: "workspace", view: { kind: "acp", revision: "fresh", connected: [], detected: [] } };
      }
      return { kind: "acp_choice", choice: { code: "model_required", valid: ["offered"] } };
    });
    const mount = await openProfiles();
    await vi.waitFor(() => expect(mount.getByText("ACP agents")).toBeEnabled());
    fireEvent.click(mount.getByText("ACP agents"));
    await vi.waitFor(() => expect(mount.getByText("Custom agent")).toBeEnabled());
    fireEvent.click(mount.getByText("Custom agent"));
    const input = (label: string, value: string) => fireEvent.input(mount.getByLabelText(label), { target: { value } });
    input("Connection name", "my-agent");
    input("Agent command", "private-command");
    fireEvent.click(mount.getByText("Add argument"));
    input("Argument 1", "two words");
    fireEvent.click(mount.getByText("Connect agent"));
    await vi.waitFor(() => expect(mount.getByText("offered")).toBeEnabled());
    input("Agent command", "replacement");
    expect(mount.queryByText("offered")).toBeNull();
    fireEvent.click(mount.getByRole("button", { name: "May" }));
    expect(mount.queryByDisplayValue("replacement")).toBeNull();
    expect(mayCalls()).toHaveLength(3);
  });

  it("coalesces reconnects during a skills read and refreshes the same profile", async () => {
    const [live, setLive] = createSignal(true);
    const first = pendingReply<Record<string, unknown>>();
    const listing = { kind: "skills", name: "Fresh", revision: "new", profile: "prof-2", skills: [] };
    let reads = 0;
    mockMay((body) => {
      if (body.action === "profiles") {
        return { kind: "profiles", view: profilesView({ selected: "prof-2", session: null }) };
      }
      reads += 1;
      return reads === 1 ? first.promise : { kind: "workspace", view: listing };
    });
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    fireEvent.click(mount.getByRole("button", { name: "May" }));
    fireEvent.click(mount.getByRole("button", { name: "Profiles" }));
    await vi.waitFor(() => expect(mount.getByText("Skills")).toBeEnabled());
    fireEvent.click(mount.getByText("Skills"));
    for (const up of [false, true, false, true]) setLive(up);
    expect(reads).toBe(1);
    first.resolve({ kind: "workspace", view: { ...listing, name: "Old", revision: "old" } });
    await mount.findByText("Skills: Fresh");
    expect(mayCalls().slice(1)).toEqual(Array(2).fill({
      action: "workspace", request: { kind: "skills", profile: "prof-2" },
    }));
  });

  it("keeps a late rate limit after dismissal without reopening private content", async () => {
    const held = pendingReply<Response>();
    const cooldown = vi.fn();
    mockMay((body) => body.action === "profiles"
      ? { kind: "profiles", view: profilesView() }
      : held.promise);
    const mount = render(() => <MayActions sessionId={SESSION} onRetryUntil={cooldown} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Profiles");
    await vi.waitFor(() => expect(mount.getByText("Home memory")).toBeEnabled());
    click("Home memory");
    click("May");
    held.resolve(new Response(JSON.stringify({
      type: "https://flyco.dev/problems/request-budget-exhausted",
      status: 429, title: "Throttled", detail: "Wait",
    }), {
      status: 429, headers: { "content-type": "application/problem+json", "retry-after": "30" },
    }));
    await vi.waitFor(() => expect(cooldown).toHaveBeenCalledOnce());
    click("May");
    click("Profiles");
    expect(mayCalls()).toHaveLength(2);
    expect(mount.queryByRole("textbox", { name: /Home memory/ })).toBeNull();
  });

  it("saves home memory only on explicit save, retaining a dirty draft across invalidation and refusal", async () => {
    const [section, setSection] = createSignal<{ type: "may_work_changed"; section: "profiles" } | null>(null);
    const memory = { kind: "home_memory", content: "original", revision: "index-1" };
    mockMay((body) => {
      if (body.action === "profiles") return { kind: "profiles", view: profilesView() };
      if ((body.request as { kind: string }).kind === "home_memory") {
        return { kind: "workspace", view: memory };
      }
      return { kind: "refused", message: "Home memory changed" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} workSection={section()} />);
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Profiles");
    await mount.findByText("Daily");
    await vi.waitFor(() => expect(mount.getByText("Home memory")).toBeEnabled());
    click("Home memory");
    const field = await mount.findByDisplayValue("original");
    await vi.waitFor(() => expect(field).toBeEnabled());
    expect(mayCalls().at(-1)).toEqual({ action: "workspace", request: { kind: "home_memory" } });
    const content = "private note\nsecond line\n";
    fireEvent.input(field, { target: { value: content } });
    fireEvent.keyDown(field, { key: "Enter" });
    fireEvent.blur(field);
    setSection({ type: "may_work_changed", section: "profiles" });
    await mount.findByText(/Workspace changed/);
    expect(mayCalls()).toHaveLength(2);
    click("Save home memory");
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace", request: { kind: "save_home_memory", revision: "index-1", content },
    });
    await mount.findByText("Home memory changed");
    expect(field).toHaveValue(content);
    await vi.waitFor(() => expect(mount.getByText("Discard & reload")).toBeEnabled());
    memory.content = "replacement";
    click("Discard & reload");
    await mount.findByDisplayValue("replacement");
    expect(mount.getByRole("button", { name: "Save home memory" })).toBeDisabled();
  });

  it("targets the loaded skill profile and directory, never a display name or stale confirmation", async () => {
    const skills = {
      kind: "skills", name: "Other", profile: "prof-2", revision: "list-1",
      skills: [{ name: "Review", dirName: "git.review", description: "Review a patch", source: "github:team/tools" }],
    };
    mockMay((body) => {
      if (body.action === "profiles") {
        return { kind: "profiles", view: profilesView({ selected: "prof-2", session: null }) };
      }
      return { kind: "workspace", view: skills };
    });
    const mount = await openProfiles();
    const click = (name: string) => fireEvent.click(mount.getByRole("button", { name }));
    await vi.waitFor(() => expect(mount.getByText("Skills")).toBeEnabled());
    click("Skills");
    await mount.findByText("Skills: Other");
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace", request: { kind: "skills", profile: "prof-2" },
    });
    await vi.waitFor(() => expect(mount.getByText("Remove git.review")).toBeEnabled());
    click("Remove git.review");
    expect(mount.getByText("Confirm removal of git.review")).toBeInTheDocument();
    skills.revision = "list-2";
    click("Refresh");
    await vi.waitFor(() => expect(mount.queryByText("Confirm removal of git.review")).toBeNull());
    await vi.waitFor(() => expect(mount.getByText("Remove git.review")).toBeEnabled());
    click("Remove git.review");
    click("Confirm removal of git.review");
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "remove_skill", profile: "prof-2", revision: "list-2", directory: "git.review" },
    });
    await vi.waitFor(() => expect(mount.getByLabelText("Skill repository")).not.toBeDisabled());
    fireEvent.input(mount.getByLabelText("Skill repository"), { target: { value: " team/tools " } });
    click("Install skills");
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "install_skills", profile: "prof-2", revision: "list-2", repo: "team/tools" },
    });
  });

  it("opens with a profiles read and shows rows, badges and the session card", async () => {
    mockMay(() => ({ kind: "profiles", view: profilesView() }));
    const { getByText, getByLabelText } = await openProfiles();
    expect(mayCalls()).toEqual([{ action: "profiles" }]);
    expect(getByText("current")).toBeInTheDocument();
    expect(getByText("viewing")).toBeInTheDocument();
    expect(getByText("reviews")).toBeInTheDocument();
    expect(getByLabelText("Session title")).toBeInTheDocument();
    expect(getByText("this session")).toBeInTheDocument();
  });

  it("selecting another profile re-reads it under that id and carries no session", async () => {
    mockMay((body) => {
      if (body.action === "profiles" && body.profile === "prof-2") {
        return {
          kind: "profiles",
          view: profilesView({ selected: "prof-2", session: null, folders: [] }),
        };
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getByText, queryByLabelText, getByLabelText } = await openProfiles();
    fireEvent.click(getByText("Other"));
    expect(mayCalls().at(-1)).toEqual({ action: "profiles", profile: "prof-2" });
    await vi.waitFor(() => expect(queryByLabelText("Session title")).toBeNull());

    // An edit under the selected profile binds that view's revision.
    const field = getByLabelText("Profile name");
    fireEvent.input(field, { target: { value: "Renamed" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(mayCalls().at(-1)).toMatchObject({
      action: "edit_profiles",
      profile: "prof-2",
      change: { kind: "rename_profile", name: "Renamed" },
    });
  });

  it("a rename posts edit_profiles signed with the view's revision", async () => {
    mockMay((body) => {
      if (body.action === "edit_profiles") {
        const view = profilesView({ revision: "rev-2" });
        const row = view.profiles[0] as Record<string, unknown>;
        row.name = "Home Base";
        return { kind: "profiles", view };
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getByLabelText, findByDisplayValue } = await openProfiles();
    const field = getByLabelText("Profile name");
    fireEvent.input(field, { target: { value: "Home Base" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(mayCalls().at(-1)).toEqual({
      action: "edit_profiles",
      profile: "prof-1",
      revision: "rev-1",
      change: { kind: "rename_profile", name: "Home Base" },
    });
    expect(await findByDisplayValue("Home Base")).toBeInTheDocument();
  });

  it("delete needs the second click and posts the exact target", async () => {
    const calls: Record<string, unknown>[] = [];
    mockMay((body) => {
      calls.push(body);
      return { kind: "profiles", view: profilesView({ revision: "rev-2" }) };
    });
    const { getAllByRole, findByRole } = await openProfiles();

    // The selected profile is `current`, so its Delete is disabled —
    // the folder's Delete is the live one.
    const deleteButtons = getAllByRole("button", { name: "Delete" });
    expect(deleteButtons[0]).toBeDisabled();
    fireEvent.click(deleteButtons[1]!);
    expect(calls).toHaveLength(1);

    fireEvent.click(await findByRole("button", { name: "Confirm reviews" }));
    expect(calls.at(-1)).toEqual({
      action: "edit_profiles",
      profile: "prof-1",
      revision: "rev-2",
      change: { kind: "delete_folder", folder: "fold-1" },
    });
    // rev-2: the mock's open read already served it.
  });

  it("unpinning a foldered session clears the folder in the same write", async () => {
    const calls: Record<string, unknown>[] = [];
    mockMay((body) => {
      calls.push(body);
      return {
        kind: "profiles",
        view: profilesView({
          session: {
            title: "live",
            pinned: true,
            archived: false,
            folderId: "fold-1",
          },
        }),
      };
    });
    const { getByRole } = await openProfiles();
    fireEvent.click(getByRole("checkbox", { name: "pinned" }));
    expect(calls.at(-1)).toEqual({
      action: "edit_profiles",
      profile: "prof-1",
      revision: "rev-1",
      change: { kind: "place_session", pinned: false, folder: null },
    });
  });

  it("a folder placement posts pinned plus the folder in one change", async () => {
    mockMay((body) => {
      if (body.action === "edit_profiles") {
        return {
          kind: "profiles",
          view: profilesView({
            revision: "rev-2",
            session: { title: "live", pinned: true, archived: false, folderId: "fold-1" },
          }),
        };
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getByLabelText } = await openProfiles();
    const pinned = getByLabelText("pinned") as HTMLInputElement;
    fireEvent.click(pinned);
    expect(mayCalls().at(-1)).toEqual({
      action: "edit_profiles",
      profile: "prof-1",
      revision: "rev-1",
      change: { kind: "place_session", pinned: true, folder: null },
    });
    // Wait for the pin reply's view (rev-2) before the placement edit.
    await vi.waitFor(() => {
      expect(getByLabelText("Folder")).not.toBeDisabled();
    });
    const select = getByLabelText("Folder") as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "fold-1" } });
    expect(mayCalls().at(-1)).toEqual({
      action: "edit_profiles",
      profile: "prof-1",
      revision: "rev-2",
      change: { kind: "place_session", pinned: true, folder: "fold-1" },
    });
  });

  it("a refresh cancels an armed delete — the remount drops the arm", async () => {
    mockMay((body) => {
      if (body.action === "edit_profiles") {
        return { kind: "profiles", view: profilesView({ revision: "rev-3" }) };
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getAllByRole, getByRole, queryByRole } = await openProfiles();
    fireEvent.click(getAllByRole("button", { name: "Delete" })[1]!);
    expect(getByRole("button", { name: "Confirm reviews" })).toBeInTheDocument();

    // A fresh view — even at the same revision — remounts the body:
    // the armed confirm dies with the view it was armed under.
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    await vi.waitFor(() =>
      expect(queryByRole("button", { name: "Confirm reviews" })).toBeNull(),
    );
  });

  it("an in-flight write cools every control down until it settles", async () => {
    let release: ((view: Record<string, unknown>) => void) | undefined;
    mockMay((body) => {
      if (body.action === "edit_profiles") {
        // Held until the test releases it — pending stays up.
        return new Promise<Record<string, unknown>>((resolve) => {
          release = resolve;
        });
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getAllByRole, getByRole, getByLabelText } = await openProfiles();
    fireEvent.click(getAllByRole("button", { name: "Delete" })[1]!);
    fireEvent.click(getByRole("button", { name: "Confirm reviews" }));

    await vi.waitFor(() => {
      expect(getByRole("button", { name: "Refresh" })).toBeDisabled();
      expect(getByLabelText("New profile name")).toBeDisabled();
      expect(getByLabelText("Profile name")).toBeDisabled();
      expect(getByLabelText("Session title")).toBeDisabled();
    });
    expect(mayCalls()).toHaveLength(2);

    release!({
      kind: "profiles",
      view: profilesView({ revision: "rev-2", folders: [] }),
    });
    await vi.waitFor(() =>
      expect(getByRole("button", { name: "Refresh" })).not.toBeDisabled(),
    );
  });

  it("Cancel disarms a delete before any write", async () => {
    const calls: Record<string, unknown>[] = [];
    mockMay((body) => {
      calls.push(body);
      return { kind: "profiles", view: profilesView() };
    });
    const { getAllByRole, getByRole, queryByRole } = await openProfiles();
    fireEvent.click(getAllByRole("button", { name: "Delete" })[1]!);
    fireEvent.click(getByRole("button", { name: "Cancel" }));
    await vi.waitFor(() =>
      expect(queryByRole("button", { name: /^Confirm/ })).toBeNull(),
    );
    expect(calls).toHaveLength(1);
  });

  it("a 429 gates every read until its wait is over", async () => {
    let limited = true;
    mockMay((body) => {
      if (body.action === "edit_profiles" && limited) {
        return Promise.resolve(
          new Response(
            JSON.stringify({
              type: "https://flyco.dev/problems/request-budget-exhausted",
              title: "Too Many Requests",
              status: 429,
              detail: "the budget named a wait",
            }),
            {
              status: 429,
              headers: {
                "content-type": "application/problem+json",
                "retry-after": "30",
              },
            },
          ),
        );
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getAllByRole, getByRole, findByText, getByLabelText } = await openProfiles();
    fireEvent.click(getAllByRole("button", { name: "Delete" })[1]!);
    fireEvent.click(getByRole("button", { name: /^Confirm/ }));
    await findByText(/the budget named a wait/);
    const sent = mayCalls().length;

    // Refresh, selection and a new edit all stay inside the cooldown —
    // nothing leaves while the server asked for a wait.
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    fireEvent.click(getByRole("button", { name: /^Other/ }));
    fireEvent.input(getByLabelText("New profile name"), {
      target: { value: "x" },
    });
    fireEvent.click(getByRole("button", { name: "Create" }));
    // The gate is synchronous — a blocked run() never starts a fetch.
    await vi.waitFor(() => expect(mayCalls().length).toBe(sent));
  });

  it("a refused first read shows the notice and Refresh still works", async () => {
    let refused = true;
    mockMay(() =>
      refused
        ? { kind: "refused", message: "the profiles could not be read" }
        : { kind: "profiles", view: profilesView() },
    );
    const { findByText, queryByText, getByRole } = openPanel();
    await findByText(/the profiles could not be read/);
    await vi.waitFor(() => expect(queryByText("Loading…")).toBeNull());

    // No pending request, no view — the panel never pretends to load.
    refused = false;
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    await findByText("Daily");
  });

  it("a refusal shows the notice and never rebases the draft", async () => {
    mockMay((body) => {
      if (body.action === "edit_profiles") {
        return { kind: "refused", message: "the profiles changed since they were read" };
      }
      return { kind: "profiles", view: profilesView() };
    });
    const { getByLabelText, findByText } = await openProfiles();
    const field = getByLabelText("Folder name");
    fireEvent.input(field, { target: { value: "renamed" } });
    fireEvent.keyDown(field, { key: "Enter" });
    expect(await findByText(/the profiles changed/)).toBeInTheDocument();
  });
});

describe("May rules import", () => {
  const rulesView = (over: Record<string, unknown> = {}) => ({
    kind: "workspace",
    view: {
      kind: "rules",
      rules: {
        source: "claude",
        profile: "prof-1",
        model: "flyco::mock-model",
        effort: null,
        revision: "sig-1",
        has_rules: true,
        has_global: false,
        skills: ["linting"],
        skipped: [],
        imported: [],
        state: "ready",
        questions: [],
        approval: null,
        ...over,
      },
    },
  });
  const openRules = async (view = rulesView()) => {
    mockMay((body) =>
      (body.request as MayWorkspaceRequest)?.kind === "rules" ||
      (body.request as { kind?: string })?.kind === "import_rules"
        ? view
        : { kind: "refused", message: "unexpected" });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    fireEvent.click(mount.getByRole("button", { name: "May" }));
    fireEvent.click(mount.getByRole("button", { name: "Import rules" }));
    await vi.waitFor(() => expect(mount.getByText(/Global rules found/)).toBeInTheDocument());
    return mount;
  };

  it("previews without writing and confirms the exact signed start", async () => {
    const mount = await openRules();
    // The preview alone never starts an import.
    expect(mayCalls()).toEqual([
      { action: "workspace", request: { kind: "rules", source: "claude" } },
    ]);
    fireEvent.click(mount.getByRole("button", { name: "Import rules and skills" }));
    expect(mayCalls()).toHaveLength(1); // armed, not sent
    fireEvent.click(mount.getByRole("button", { name: "Cancel" }));
    fireEvent.click(mount.getByRole("button", { name: "Import rules and skills" }));
    fireEvent.click(mount.getByRole("button", { name: "Confirm" }));
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "import_rules", source: "claude", revision: "sig-1" },
    });
  });

  it("a source switch drops the sheet and reads the other agent", async () => {
    let codex = false;
    mockMay((body) => {
      const request = body.request as { kind?: string; source?: string };
      if (request.kind === "rules") {
        return rulesView(codex
          ? { source: "codex", revision: "sig-2", skills: ["tracing"] }
          : {});
      }
      return { kind: "refused", message: "unexpected" };
    });
    const mount = render(() => <MayActions sessionId={SESSION} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Import rules");
    await vi.waitFor(() => expect(mount.getByText("linting")).toBeInTheDocument());
    codex = true;
    click("Codex");
    await vi.waitFor(() => expect(mount.getByText("tracing")).toBeInTheDocument());
    expect(mount.queryByText("linting")).toBeNull();
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "rules", source: "codex" },
    });
    // The confirmed import signs the CODEX sheet, not the old claude one.
    click("Import rules and skills");
    click("Confirm");
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(3));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "import_rules", source: "codex", revision: "sig-2" },
    });
  });

  it("drives a live child: approval decision and stop both sign the loaded revision", async () => {
    const live = rulesView({
      state: "waiting",
      approval: { kind: "permission", detail: "bash rm -rf build", reason: "cleanup" },
    });
    const mount = await openRules(live);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    expect(mount.getByText("bash rm -rf build")).toBeInTheDocument();
    click("Allow");
    click("Confirm");
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "decide_rules", source: "claude", revision: "sig-1", approved: true },
    });
    // The decided refusal clears pending before the next arm can land.
    await vi.waitFor(() =>
      expect(mount.getByRole("button", { name: "Stop import" })).toBeEnabled());
    click("Stop import");
    click("Cancel");
    expect(mayCalls()).toHaveLength(2);
    click("Stop import");
    click("Confirm");
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(3));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "stop_rules", source: "claude", revision: "sig-1" },
    });
  });

  it("a reconnect drops the armed confirm and rebinds to the fresh revision", async () => {
    const [live, setLive] = createSignal(true);
    let revision = "first";
    mockMay((body) =>
      (body.request as MayWorkspaceRequest)?.kind === "rules"
        ? rulesView({ revision })
        : { kind: "refused", message: "unexpected" });
    const mount = render(() => <MayActions sessionId={SESSION} machineUp relayLive={live()} />);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click("May");
    click("Import rules");
    await vi.waitFor(() => expect(mount.getByText(/Global rules found/)).toBeInTheDocument());
    click("Import rules and skills");
    expect(mount.getByRole("button", { name: "Confirm" })).toBeInTheDocument();

    // The disconnect blanks the sheet and drops the confirm — nothing
    // armed can fire while offline or against the old revision.
    setLive(false);
    expect(mount.queryByRole("button", { name: "Confirm" })).toBeNull();

    revision = "second";
    setLive(true);
    await vi.waitFor(() => expect(mount.getByText(/Global rules found/)).toBeInTheDocument());
    expect(mayCalls().filter((call) => (call.request as { kind?: string }).kind === "import_rules"))
      .toHaveLength(0);
    click("Import rules and skills");
    click("Confirm");
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(3));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: { kind: "import_rules", source: "claude", revision: "second" },
    });
  });

  it("embedded questions submit the exact answer_rules request for the loaded revision", async () => {
    const asked = rulesView({
      state: "waiting",
      questions: [{
        request: "ask-1",
        blocking: true,
        questions: [{
          section: "scope", question: "install where?", options: ["global", "profile"],
          multi_select: false,
        }],
      }],
    });
    const mount = await openRules(asked);
    const click = (name: string | RegExp) =>
      fireEvent.click(mount.getByRole("button", { name }));
    click(/Questions/);
    await vi.waitFor(() => expect(mount.getByText("install where?")).toBeInTheDocument());
    fireEvent.click(mount.getByRole("radio", { name: "global" }));
    click("Submit answers");
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    expect(mayCalls().at(-1)).toEqual({
      action: "workspace",
      request: {
        kind: "answer_rules", source: "claude", revision: "sig-1", request: "ask-1",
        answers: [{ kind: "selected", values: ["global"] }],
      },
    });
  });
});
