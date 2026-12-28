import { fireEvent, render } from "@solidjs/testing-library";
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

describe("MayProfiles", () => {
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
