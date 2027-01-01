import { fireEvent, render } from "@solidjs/testing-library";
import { createSignal } from "solid-js";
import { afterEach, describe, expect, it, vi } from "vitest";
import MayActions from "./MayActions";
import type { MayWorkSection } from "../api/client";

const SESSION = "0190e8c6-0000-7000-8000-000000000001";
const OTHER = "0190e8c6-0000-7000-8000-000000000002";

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  });
}

function mayCalls(session: string = SESSION): Array<{ body: unknown }> {
  return vi
    .mocked(fetch)
    .mock.calls.filter(([input]) =>
      String(input instanceof Request ? input.url : input).endsWith(
        `/v1/sessions/${session}/may`,
      ),
    )
    .map(([, init]) => ({ body: JSON.parse(String(init?.body ?? "null")) }));
}

/** One mock reply per may call, consumed in order. */
function replies(sequence: Array<unknown>) {
  const base = vi.mocked(fetch).getMockImplementation();
  const queue = [...sequence];
  vi.mocked(fetch).mockImplementation((input, init) => {
    const url = String(input instanceof Request ? input.url : input);
    if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
      return Promise.resolve(ok(queue.shift() ?? { kind: "refused", message: "over" }));
    }
    return base!(input, init);
  });
}

function backgroundReply() {
  return {
    kind: "background",
    work: {
      jobs: [
        {
          target: { pid: 223, identity: "job-id" },
          script: "pytest -x",
          interpreter: "bash",
          mode: "default",
          elapsed_ms: 1200,
          status: { state: "running" },
        },
        {
          target: { pid: 301, identity: "done-id" },
          script: "cargo build",
          interpreter: "bash",
          mode: "default",
          elapsed_ms: 9_000,
          status: { state: "completed", exit_code: 0 },
        },
      ],
      subagents: [
        {
          target: { runId: "41", identity: "run-id" },
          agent: "reviewer",
          prompt: "check the diff",
          prompt_tokens: 900,
          completion_tokens: 120,
          requests: 3,
          elapsed_ms: 5_000,
        },
      ],
      pipelines: [
        {
          pid: 512,
          launch_id: "9",
          instance: "open-1",
          script: "a | b",
          status: { state: "running" },
          active_step: 1,
          elapsed_ms: 800,
          expires_at: null,
          stages: [
            {
              step: 0,
              command: "a",
              status: { state: "exited", exit_code: 0 },
              duration_ms: 100,
              retained: true,
              bytes: 5,
              lines: 1,
            },
            {
              step: 1,
              command: "b",
              status: { state: "running" },
              duration_ms: null,
              retained: false,
              bytes: 0,
              lines: 0,
            },
          ],
        },
      ],
    },
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("MayWork", () => {
  it("lists background rows and stops a running job by its identity", async () => {
    replies([backgroundReply(), { kind: "stopped" }, backgroundReply()]);

    const { getByRole, findByText, queryByText } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));

    expect(mayCalls()).toEqual([{ body: { action: "background" } }]);
    await findByText("pytest -x");
    await findByText("check the diff");
    await findByText("a | b");

    // Only the running job offers a stop; two clicks on it fire the
    // kill bound to the row's identity, never the pid alone.
    const stop = getByRole("button", { name: "Stop" });
    await vi.waitFor(() => expect(stop).toBeEnabled());
    expect(queryByText("Confirm stop?")).toBeNull();
    fireEvent.click(stop);
    fireEvent.click(getByRole("button", { name: "Confirm stop?" }));

    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    expect(mayCalls()[1]).toEqual({
      body: {
        action: "kill_job",
        target: { pid: 223, identity: "job-id" },
      },
    });
    // A stop is followed by one truth refresh — the row is gone or
    // ending, never left shown optimistically.
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(3));
    expect(mayCalls()[2]).toEqual({ body: { action: "background" } });
  });

  it("reads job output then the next chunk from the cursor", async () => {
    replies([
      backgroundReply(),
      {
        kind: "output",
        target: { kind: "job", target: { pid: 223, identity: "job-id" } },
        cursor: 5,
        bytes: "aGVsbG8=",
        status: { state: "running" },
        stage_status: null,
        total_bytes: null,
      },
      {
        kind: "output",
        target: { kind: "job", target: { pid: 223, identity: "job-id" } },
        cursor: 9,
        bytes: "IHdvcmxk",
        status: { state: "running" },
        stage_status: null,
        total_bytes: null,
      },
    ]);

    const { getByRole, getAllByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("pytest -x");

    const read = getAllByRole("button", { name: "Read" })[0]!;

    await vi.waitFor(() => expect(read).toBeEnabled());
    fireEvent.click(read);
    let calls = mayCalls();
    await vi.waitFor(() => expect(calls).toHaveLength(2));
    calls = mayCalls();
    expect(calls[1]).toEqual({
      body: {
        action: "read_output",
        target: { kind: "job", target: { pid: 223, identity: "job-id" } },
        cursor: 0,
      },
    });
    await findByText("hello");
    const more = getByRole("button", { name: "More" });
    await vi.waitFor(() => expect(more).toBeEnabled());
    fireEvent.click(more);
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(3));
    calls = mayCalls();
    expect(calls[2]).toEqual({
      body: {
        action: "read_output",
        target: { kind: "job", target: { pid: 223, identity: "job-id" } },
        cursor: 5,
      },
    });
    await findByText("hello world");
  });

  it("cancels a subagent run by its bound identity", async () => {
    replies([backgroundReply(), { kind: "stopped" }, backgroundReply()]);
    const { getByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("check the diff");

    const cancel = getByRole("button", { name: "Cancel" });
    await vi.waitFor(() => expect(cancel).toBeEnabled());
    fireEvent.click(cancel);
    fireEvent.click(getByRole("button", { name: "Confirm cancel?" }));
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    const calls = mayCalls();
    expect(calls[1]).toEqual({
      body: {
        action: "cancel_subagent",
        target: { runId: "41", identity: "run-id" },
      },
    });
  });

  it("edits and saves the task list under its revision, holding the draft on conflict", async () => {
    replies([
      {
        kind: "tasks",
        revision: "rev-1",
        content: "- [ ] first\n",
        plan: "draft",
      },
      // The save is refused — a concurrent edit moved the revision.
      { kind: "refused", message: "the task list changed since it was read" },
      // The trailing re-read lands beside the draft — Reload adopts it.
      {
        kind: "tasks",
        revision: "rev-2",
        content: "- [ ] someone else\n",
        plan: "draft",
      },
      {
        kind: "tasks",
        revision: "rev-3",
        content: "- [ ] someone else\n",
        plan: "draft",
      },
    ]);

    const { getByRole, findByText, findByRole } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Tasks" }));
    expect(mayCalls()).toEqual([{ body: { action: "tasks" } }]);

    const editor = await findByRole("textbox", { name: "Task list editor" });
    await vi.waitFor(() => expect(editor).toHaveValue("- [ ] first\n"));
    fireEvent.input(editor, { target: { value: "- [ ] first\n\n- [x] mine\n" } });
    const save = getByRole("button", { name: "Save" });
    await vi.waitFor(() => expect(save).toBeEnabled());
    fireEvent.click(save);

    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    let calls = mayCalls();
    expect(calls[1]).toEqual({
      body: {
        action: "save_tasks",
        revision: "rev-1",
        content: "- [ ] first\n\n- [x] mine\n",
      },
    });
    await findByText(/the task list changed since it was read/);
    // The draft is held — nothing re-reads over it until the user
    // asks: Refresh reads the newer list beside the draft.
    expect(getByRole("textbox", { name: "Task list editor" })).toHaveValue(
      "- [ ] first\n\n- [x] mine\n",
    );
    const manual = getByRole("button", { name: "Refresh" });
    await vi.waitFor(() => expect(manual).toBeEnabled());
    fireEvent.click(manual);
    // The newer read waits beside it — Reload adopts its pair.
    await vi.waitFor(() =>
      expect(getByRole("button", { name: "Reload" })).toBeInTheDocument(),
    );
    fireEvent.click(getByRole("button", { name: "Reload" }));
    expect(getByRole("textbox", { name: "Task list editor" })).toHaveValue(
      "- [ ] someone else\n",
    );
    // An edit over the adopted text saves under ITS revision — rev-2.
    fireEvent.input(getByRole("textbox", { name: "Task list editor" }), {
      target: { value: "- [ ] someone else\n- [x] mine\n" },
    });
    const retry = getByRole("button", { name: "Save" });
    await vi.waitFor(() => expect(retry).toBeEnabled());
    fireEvent.click(retry);
    await vi.waitFor(() =>
      expect(mayCalls().at(-1)?.body).toEqual({
        action: "save_tasks",
        revision: "rev-2",
        content: "- [ ] someone else\n- [x] mine\n",
      }),
    );
  });

  it("lists repositories and the swarm board", async () => {
    replies([
      {
        kind: "repositories",
        issues: [{ number: 458, title: "the work surface", closed: false }],
        prs: [
          {
            number: 77,
            repo: "lexoliu/flyco",
            title: "the patch",
            state: "open",
            backend: "github",
            checks: { pending: 1, passed: 2, failed: 0 },
            transition: { kind: "check_failed", actor: "ci", time: "2026-03-01T01:00:00Z" },
          },
        ],
        clones: [{ source: "https://example.com/r.git", path: "/work/flyco", local: false }],
      },
      {
        kind: "swarm",
        boards: [
          {
            name: "work",
            epoch: 3,
            max_seq: 9,
            members: [
              { name: "lead", address: "lead", activity: "running", roots: ["/srv"] },
            ],
            messages: [
              {
                seq: 8,
                sender: "lead",
                kind: "post",
                body: "kick the tires",
                time: "2026-03-01T02:00:00Z",
              },
            ],
          },
        ],
      },
    ]);

    const { getByRole, getAllByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Repos" }));
    expect(mayCalls()).toEqual([{ body: { action: "repositories" } }]);
    await findByText("the work surface");
    await findByText("the patch");
    await findByText("https://example.com/r.git");

    fireEvent.click(getAllByRole("button", { name: "Back to May actions" })[0]!);
    fireEvent.click(getByRole("button", { name: "Swarm" }));
    await findByText("work");
    await findByText("kick the tires");
    await findByText(/running — \/srv/);
  });

  it("refreshes the open view on a may_work event — never a closed one", async () => {
    replies([backgroundReply(), backgroundReply()]);
    const [section, setSection] = createSignal<{ type: "may_work_changed"; section: MayWorkSection } | null>(null);
    const { getByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} workSection={section()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("pytest -x");

    // A repositories event does not touch the jobs panel.
    setSection({ type: "may_work_changed", section: "repositories" });
    await Promise.resolve();
    expect(mayCalls()).toHaveLength(1);

    // A background event fires exactly one refresh.
    setSection({ type: "may_work_changed", section: "background" });
    await vi.waitFor(() => expect(mayCalls()).toHaveLength(2));
    expect(mayCalls()[1]).toEqual({ body: { action: "background" } });
  });

  it("a dirty draft holds the tasks refresh", async () => {
    replies([
      { kind: "tasks", revision: "r1", content: "- [ ] a\n", plan: "draft" },
    ]);
    const [section, setSection] = createSignal<{ type: "may_work_changed"; section: MayWorkSection } | null>(null);
    const { getByRole, findByRole } = render(() => (
      <MayActions sessionId={SESSION} workSection={section()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Tasks" }));
    const editor = await findByRole("textbox", { name: "Task list editor" });
    fireEvent.input(editor, { target: { value: "- [ ] a\n\nedit\n" } });

    setSection({ type: "may_work_changed", section: "tasks" });
    await Promise.resolve();
    await Promise.resolve();
    expect(mayCalls()).toHaveLength(1);
  });

  it("shows a refused reply rather than acting on it", async () => {
    replies([{ kind: "refused", message: "the session is paused" }]);
    const { getByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("the session is paused");
  });

  it("a refusal holds the stream until a manual refresh lands", async () => {
    // The first read refused; the next answers — the stream's own
    // refreshes stay off between them.
    replies([
      { kind: "refused", message: "the session is paused" },
      backgroundReply(),
      backgroundReply(),
      backgroundReply(),
    ]);
    const [section, setSection] = createSignal<{
      type: "may_work_changed";
      section: MayWorkSection;
    } | null>(null);
    const { getByRole, findByText } = render(() => (
      <MayActions sessionId={SESSION} workSection={section()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("the session is paused");

    // A `may_work` event while refused does not fire.
    const calls = () => mayCalls().length;
    const before = calls();
    setSection({ type: "may_work_changed", section: "background" });
    await new Promise((resolve) => setTimeout(resolve, 30));
    expect(calls()).toBe(before);

    // The manual refresh lands — autos resume; the next event fires.
    const refresh = getByRole("button", { name: "Refresh" });
    await vi.waitFor(() => expect(refresh).toBeEnabled());
    fireEvent.click(refresh);
    await findByText("pytest -x");
    setSection({ type: "may_work_changed", section: "background" });
    await vi.waitFor(() => expect(calls()).toBe(before + 2));
  });

  it("a different session's panel drops its predecessor's replies", async () => {
    let resolveOld: ((value: Response) => void) | undefined;
    replies([]);
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${OTHER}/may`)) {
        return Promise.resolve(ok({ kind: "refused", message: "new" }));
      }
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        return new Promise<Response>((resolve) => {
          resolveOld = resolve;
        });
      }
      return base!(input, init);
    });

    const [session, setSession] = createSignal(SESSION);
    const { getByRole, findByText } = render(() => (
      <MayActions sessionId={session()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Jobs" }));

    // The session switches while the old read is in flight — the new
    // session's own panel shows and its actions run.
    setSession(OTHER);
    fireEvent.click(getByRole("button", { name: "Jobs" }));
    await findByText("new");

    // The old reply landing now belongs to nobody — the panel shows
    // the new session's refusal, not a late payload.
    resolveOld?.(ok(backgroundReply()));
    await Promise.resolve();
    await findByText("new");
    expect(mayCalls(SESSION)).toHaveLength(1);
    expect(mayCalls(OTHER)).toHaveLength(1);
  });
});

describe("repositories review", () => {
  const HEAD = "0123456789abcdef0123456789abcdef01234567";
  const reviewable = (n: number, head: string | null) => ({
    number: n,
    repo: "lexoliu/flyco",
    title: `patch ${n}`,
    state: "open",
    backend: "may",
    checks: null,
    transition: null,
    review: { identity: `h${n}`, head },
  });
  const plain = (n: number) => ({
    number: n,
    repo: "lexoliu/flyco",
    title: `patch ${n}`,
    state: "open",
    backend: "may",
    checks: null,
    transition: null,
    review: null,
  });

  async function openRepos(prs: unknown[], extra: unknown[] = []) {
    replies([
      { kind: "repositories", issues: [], prs, clones: [] },
      ...extra,
    ]);
    const rendered = render(() => <MayActions sessionId={SESSION} />);
    fireEvent.click(rendered.getByRole("button", { name: "May" }));
    fireEvent.click(rendered.getByRole("button", { name: "Repos" }));
    await rendered.findByText("Pull requests");
    return rendered;
  }

  it("arms merge only with a verified head; confirm posts the frozen call", async () => {
    const { findByText, getByRole, getAllByRole, queryByText } = await openRepos(
      [reviewable(77, HEAD), plain(78), reviewable(79, null)],
      [
        { kind: "pr_reviewed", identity: "h77", decision: "merge", outcome: "merged" },
        { kind: "repositories", issues: [], prs: [plain(78)], clones: [] },
      ],
    );
    // The plain row offers nothing; the head-less row is close-only.
    await findByText("patch 79");
    const mergeButtons = getAllByRole("button", { name: "Merge" });
    expect(mergeButtons).toHaveLength(1);
    await findByText("no head — close only");
    // Arm merge on #77 — the frozen row shows the full head.
    fireEvent.click(mergeButtons[0]!);
    await findByText("Merge lexoliu/flyco #77");
    await findByText(`head ${HEAD}`);
    fireEvent.click(getByRole("button", { name: "Confirm" }));
    await vi.waitFor(() =>
      expect(mayCalls().some(
        (c) =>
          (c.body as { action?: string }).action === "review_pr" &&
          (c.body as { identity?: string }).identity === "h77" &&
          (c.body as { decision?: string }).decision === "merge",
      )).toBe(true),
    );
    await findByText("Merged");
    // The ack's own trailing refresh re-reads the listing.
    await vi.waitFor(() =>
      expect(
        mayCalls().filter(
          (c) => (c.body as { action?: string }).action === "repositories",
        ).length,
      ).toBe(2),
    );
    expect(queryByText("patch 77")).toBeNull();
  });

  it("cancel drops the arm and a refusal lands as a fixed error", async () => {
    const { findByText, getByRole } = await openRepos(
      [reviewable(79, null)],
      [{ kind: "refused", message: "the session is paused" }],
    );
    await findByText("patch 79");
    const close = getByRole("button", { name: "Close" });
    await vi.waitFor(() =>
      expect((close as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(close);
    await findByText("Close lexoliu/flyco #79");
    fireEvent.click(getByRole("button", { name: "Cancel" }));
    await findByText("Close"); // back to the decision button
    // Arm again — a refusal lands as an error and clears the arm.
    const again = getByRole("button", { name: "Close" });
    await vi.waitFor(() =>
      expect((again as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(again);
    fireEvent.click(getByRole("button", { name: "Confirm" }));
    await findByText("the session is paused");
  });

  it("a mismatched ack never becomes this panel's result", async () => {
    const { findByText, getByRole, queryByText } = await openRepos(
      [reviewable(77, HEAD)],
      [
        { kind: "pr_reviewed", identity: "h-other", decision: "merge", outcome: "merged" },
      ],
    );
    await findByText("patch 77");
    const merge = getByRole("button", { name: "Merge" });
    await vi.waitFor(() =>
      expect((merge as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(merge);
    fireEvent.click(getByRole("button", { name: "Confirm" }));
    await findByText("the review answer did not match the request");
    expect(queryByText("Merged")).toBeNull();
  });

  it("a submitted ack is not a terminal word and refresh re-lists", async () => {
    const { findByText, getByRole } = await openRepos(
      [reviewable(77, HEAD)],
      [
        { kind: "pr_reviewed", identity: "h77", decision: "merge", outcome: "submitted" },
        { kind: "repositories", issues: [], prs: [reviewable(77, HEAD)], clones: [] },
      ],
    );
    await findByText("patch 77");
    const merge = getByRole("button", { name: "Merge" });
    await vi.waitFor(() =>
      expect((merge as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(merge);
    fireEvent.click(getByRole("button", { name: "Confirm" }));
    await findByText("Submitted");
    await vi.waitFor(() =>
      expect(
        mayCalls().filter(
          (c) => (c.body as { action?: string }).action === "repositories",
        ).length,
      ).toBe(2),
    );
  });

  it("a moved listing retires the arm", async () => {
    const moved = { ...reviewable(77, HEAD), review: { identity: "h-moved", head: HEAD } };
    const { findByText, getByRole, queryByText } = await openRepos(
      [reviewable(77, HEAD)],
      [{ kind: "repositories", issues: [], prs: [moved], clones: [] }],
    );
    await findByText("patch 77");
    const merge = getByRole("button", { name: "Merge" });
    await vi.waitFor(() =>
      expect((merge as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(merge);
    await findByText("Merge lexoliu/flyco #77");
    // The refresh lands a different handle — the frozen call is gone.
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    await vi.waitFor(() => {
      expect(queryByText("Merge lexoliu/flyco #77")).toBeNull();
    });
    // The new handle's own arm is fresh — the old call could not fire.
    await vi.waitFor(() =>
      expect(
        (getByRole("button", { name: "Merge" }) as HTMLButtonElement).disabled,
      ).toBe(false),
    );
    fireEvent.click(getByRole("button", { name: "Merge" }));
    fireEvent.click(getByRole("button", { name: "Confirm" }));
    await vi.waitFor(() =>
      expect(mayCalls().some(
        (c) =>
          (c.body as { action?: string }).action === "review_pr" &&
          (c.body as { identity?: string }).identity === "h-moved",
      )).toBe(true),
    );
  });
  it("a machine loss clears the arm, the listing and pending", async () => {
    const [up, setUp] = createSignal(true);
    replies([{ kind: "repositories", issues: [], prs: [reviewable(77, HEAD)], clones: [] }]);
    const { findByText, getByRole, queryByText } = render(() => (
      <MayActions sessionId={SESSION} machineUp={up()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Repos" }));
    await findByText("patch 77");
    const merge = getByRole("button", { name: "Merge" });
    await vi.waitFor(() =>
      expect((merge as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(merge);
    await findByText("Merge lexoliu/flyco #77");

    // The link dies — the arm, the listing and any in-flight read go.
    setUp(false);
    await vi.waitFor(() => {
      expect(queryByText("Merge lexoliu/flyco #77")).toBeNull();
      expect(queryByText("patch 77")).toBeNull();
    });
    // The reload button carries the empty state, never the old rows.
  });

  it("a delayed Refresh reply after disconnect lands on nobody", async () => {
    let resolveRefresh: ((r: Response) => void) | undefined;
    const base = vi.mocked(fetch).getMockImplementation();
    const queue: unknown[] = [];
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = String(input instanceof Request ? input.url : input);
      if (url.endsWith(`/v1/sessions/${SESSION}/may`)) {
        const held = queue.shift();
        if (held !== undefined) return Promise.resolve(ok(held));
        return new Promise<Response>((resolve) => {
          resolveRefresh = resolve;
        });
      }
      return base!(input, init);
    });
    queue.push({ kind: "repositories", issues: [], prs: [reviewable(77, HEAD)], clones: [] });
    const [up, setUp] = createSignal(true);
    const { findByText, getByRole, queryByText } = render(() => (
      <MayActions sessionId={SESSION} machineUp={up()} />
    ));
    fireEvent.click(getByRole("button", { name: "May" }));
    fireEvent.click(getByRole("button", { name: "Repos" }));
    await findByText("patch 77");
    const merge = getByRole("button", { name: "Merge" });
    await vi.waitFor(() =>
      expect((merge as HTMLButtonElement).disabled).toBe(false),
    );
    fireEvent.click(merge);
    await findByText("Merge lexoliu/flyco #77");

    // A Refresh leaves, the link dies under it, then its reply lands.
    fireEvent.click(getByRole("button", { name: "Refresh" }));
    await vi.waitFor(() => expect(resolveRefresh).toBeDefined());
    setUp(false);
    const late = ok({
      kind: "repositories",
      issues: [],
      prs: [reviewable(88, HEAD)],
      clones: [],
    });
    resolveRefresh!(late);
    await vi.waitFor(() => expect(late.bodyUsed).toBe(true));
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(queryByText("patch 88")).toBeNull();
    await vi.waitFor(() => {
      expect(queryByText("patch 77")).toBeNull();
      expect(queryByText("Merge lexoliu/flyco #77")).toBeNull();
    });
  });

});
