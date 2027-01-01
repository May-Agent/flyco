/**
 * The composer's local May resume: the picker opens only under the `may`
 * agent, the user chooses the db and the session, nothing sends until
 * the composer itself sends, and a picker left across a harness switch
 * or a cancel can never send a stale resume.
 */
import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiProblem } from "../api/problem";
import { render, fireEvent } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import Composer from "./Composer";
import type { Readiness } from "./Readiness";
import type { ModelAccountView, ProviderAccountView } from "../api/client";
import type { NewSessionInput } from "../api/sessions";
import type { MayResumeReply, MayResumeRequest } from "../lib/mayResume.worker";
import { rememberRepo } from "../lib/localPreferences";

const MAY_MODELS = [
  {
    id: "gpt-5.6-terra",
    label: "GPT-5.6 Terra",
    description: "GPT-5.6 Terra · Latest",
    is_default: true,
    efforts: [],
    default_effort: null,
  },
];

function chatgpt(id = "acct-gpt"): ModelAccountView {
  return {
    id,
    provider: "openai",
    label: "me@chatgpt",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: 1_787_003_600,
    harnesses: ["claude_code", "may"],
    models: MAY_MODELS,
  };
}

const compute: ProviderAccountView = {
  id: "compute-1",
  kind: "codespaces",
  label: "GitHub",
  linked_at_unix: 1_787_000_000,
};

let readiness: Readiness = {
  harness: () => [],
  compute: () => [compute],
  models: () => [chatgpt()],
  hasAgent: () => true,
  ready: () => true,
  loading: () => false,
  error: () => undefined,
  refresh: () => Promise.resolve(),
};

vi.mock("./Readiness", () => ({
  useReadiness: (): Readiness => readiness,
}));

/** The worker's posted traffic and its canned answers. */
const workers: FakeWorker[] = [];
let nextBehavior: "normal" | "hold" | "fail" = "normal";

class FakeWorker {
  onmessage: ((event: MessageEvent<MayResumeReply>) => void) | null = null;
  onerror: (() => void) | null = null;
  terminated = false;
  posted: MayResumeRequest[] = [];
  behavior = nextBehavior;

  constructor() {
    workers.push(this);
  }

  postMessage(message: MayResumeRequest): void {
    this.posted.push(message);
    if (this.behavior === "hold") {
      return;
    }
    queueMicrotask(() => {
      const reply: MayResumeReply =
        this.behavior === "fail"
          ? { kind: "error", generation: message.generation, error: "the history db could not be read" }
          : message.kind === "load"
            ? {
                kind: "sessions",
                generation: message.generation,
                sessions: [{ id: "old-session", title: "the conversation", archived: false }],
              }
            : {
                kind: "payload",
                generation: message.generation,
                sourceId: message.kind === "payload" ? message.sessionId : "import-codex",
                transcript: new Blob(['{"type":"history"}\n']),
              };
      this.onmessage?.({ data: reply } as MessageEvent<MayResumeReply>);
    });
  }

  terminate(): void {
    this.terminated = true;
  }
}

vi.stubGlobal("Worker", FakeWorker);

afterEach(() => {
  workers.length = 0;
  nextBehavior = "normal";
  vi.useRealTimers();
  vi.restoreAllMocks();
});

function mount() {
  rememberRepo("octocat/hello-world");
  const history = createMemoryHistory();
  history.set({ value: "/", replace: true, scroll: false });
  const sent = vi.fn((_: NewSessionInput) => Promise.resolve());
  const result = render(() => (
    <MemoryRouter history={history}>
      <Route path="/" component={() => <Composer onSend={sent} />} />
    </MemoryRouter>
  ));
  return { ...result, sent };
}

async function chooseMay(ui: ReturnType<typeof mount>): Promise<void> {
  const chip = await ui.findByRole("button", { name: "Claude Code" });
  chip.click();
  const may = await ui.findByRole("button", { name: /^May/ });
  may.click();
}

/** Picks `history.db` on the direct input and selects `old-session`. */
async function pickSession(ui: ReturnType<typeof mount>): Promise<void> {
  (await ui.findByRole("button", { name: "Resume local May session" })).click();
  const input = ui.container.querySelector<HTMLInputElement>(
    'input[type="file"]:not([webkitdirectory])',
  );
  if (input === null) {
    throw new Error("the direct db input is missing");
  }
  fireEvent.change(input, { target: { files: [new File(["db"], "history.db")] } });
  const row = await ui.findByRole("option", { name: /old-session/ });
  row.click();
  // The pick is the prepared state — aria-selected is the readiness.
  await vi.waitFor(() => expect(row.getAttribute("aria-selected")).toBe("true"));
}

describe("the composer's local May resume", () => {
  it("opens the picker only under `may`, prepares on pick, sends explicitly", async () => {
    const ui = mount();

    // Under a non-May agent there is no resume affordance at all.
    expect(ui.queryByRole("button", { name: "Resume local May session" })).toBeNull();
    await chooseMay(ui);
    const button = await ui.findByRole("button", { name: "Resume local May session" });
    expect(button).toBeInTheDocument();

    await pickSession(ui);
    // Nothing auto-sends: the transcript waits for the composer's send.
    expect(ui.sent.mock.calls).toHaveLength(0);

    const send = await ui.findByRole("button", { name: "Resume May session" });
    send.click();
    await vi.waitFor(() => expect(ui.sent.mock.calls.length).toBe(1));
    const input = ui.sent.mock.calls[0]![0];
    expect(input.harness).toBe("may");
    expect(input.prompt).toBe("");
    expect(input.modelAccountId).toBe("acct-gpt");
    expect(input.mayResume?.sourceId).toBe("old-session");
    expect(input.mayResume?.transcript).toBeInstanceOf(Blob);
  });

  it("blocks the send while the picker is open without a prepared resume", async () => {
    const ui = mount();
    await chooseMay(ui);
    (await ui.findByRole("button", { name: "Resume local May session" })).click();
    const input = ui.container.querySelector<HTMLInputElement>(
      'input[type="file"]:not([webkitdirectory])',
    );
    fireEvent.change(input!, { target: { files: [new File(["db"], "history.db")] } });
    await ui.findByRole("option", { name: /old-session/ });
    // Listed but not yet picked — the action is the blocker itself.
    const send = await ui.findByRole("button", { name: "Pick the session to resume first" });
    send.click();
    expect(ui.sent.mock.calls).toHaveLength(0);
  });

  it("drops the prepared resume on cancel and on a harness switch", async () => {
    const ui = mount();
    await chooseMay(ui);
    await pickSession(ui);

    // Cancel clears the prepared resume and kills the worker.
    (await ui.findByRole("button", { name: "Cancel" })).click();
    await vi.waitFor(() => expect(workers[0]?.terminated).toBe(true));

    await pickSession(ui);
    // Switching away clears the prepared resume: back on Claude the
    // affordance and its payload are gone.
    const chip = await ui.findByRole("button", { name: /^May/ });
    chip.click();
    const claude = await ui.findByRole("button", { name: /Claude Code/ });
    claude.click();
    await vi.waitFor(() =>
      expect(ui.queryByRole("button", { name: "Resume local May session" })).toBeNull(),
    );
    await vi.waitFor(() => expect(workers[workers.length - 1]?.terminated).toBe(true));
    // A stale send could only be a plain session — and still needs a prompt.
    await ui.findByRole("button", { name: "Describe a task first" });
  });
  it("keeps the typed draft out of the resume and preserves it", async () => {
    const ui = mount();
    await chooseMay(ui);
    const box = (await ui.findByLabelText("Describe a task")) as HTMLTextAreaElement;
    box.value = "kept draft";
    box.dispatchEvent(new Event("input", { bubbles: true }));

    await pickSession(ui);
    (await ui.findByRole("button", { name: "Resume May session" })).click();
    await vi.waitFor(() => expect(ui.sent.mock.calls.length).toBe(1));
    expect(ui.sent.mock.calls[0]![0].prompt).toBe("");
    expect(box.value).toBe("kept draft");
  });

  it("cancels a load still in flight and nothing lands after it", async () => {
    nextBehavior = "hold";
    const ui = mount();
    await chooseMay(ui);
    (await ui.findByRole("button", { name: "Resume local May session" })).click();
    const input = ui.container.querySelector<HTMLInputElement>(
      'input[type="file"]:not([webkitdirectory])',
    );
    fireEvent.change(input!, { target: { files: [new File(["db"], "history.db")] } });
    // The worker holds the load; cancel must terminate it mid-flight.
    (await ui.findByRole("button", { name: "Cancel" })).click();
    await vi.waitFor(() => expect(workers[0]?.terminated).toBe(true));
    expect(ui.sent.mock.calls).toHaveLength(0);
  });

  it("imports a Codex transcript pick, shows its name, sends explicitly", async () => {
    const ui = mount();
    await chooseMay(ui);
    (await ui.findByRole("button", { name: "Resume local May session" })).click();
    (await ui.findByRole("button", { name: "Codex transcript" })).click();
    const input = ui.container.querySelector<HTMLInputElement>(
      'input[type="file"][accept]',
    );
    expect(input).not.toBeNull();
    fireEvent.change(input!, {
      target: { files: [new File(['{"type":"x"}\n'], "rollout-abc.jsonl")] },
    });
    // The fake worker answers the import kind with the synthetic id.
    await vi.waitFor(() =>
      expect(workers[0]?.posted.some((m) => m.kind === "import")).toBe(true),
    );
    await ui.findByText(/rollout-abc\.jsonl/);
    const send = await ui.findByRole("button", { name: "Resume May session" });
    send.click();
    await vi.waitFor(() => expect(ui.sent.mock.calls.length).toBe(1));
    const input_ = ui.sent.mock.calls[0]![0];
    expect(input_.mayResume?.sourceId).toBe("import-codex");
    expect(input_.prompt).toBe("");
  });

  it("a failed second selection leaves no stale payload to send", async () => {
    const ui = mount();
    await chooseMay(ui);
    await pickSession(ui);
    // Prepared once — then the next selection's read fails.
    nextBehavior = "fail";
    const input = ui.container.querySelector<HTMLInputElement>(
      'input[type="file"]:not([webkitdirectory])',
    );
    fireEvent.change(input!, { target: { files: [new File(["db"], "history.db")] } });
    await ui.findByText(/history db could not be read|not a May history file/);
    // The prepared resume is gone: the action falls back to the prompt gate.
    await ui.findByRole("button", { name: "Pick the session to resume first" });
    expect(ui.sent.mock.calls).toHaveLength(0);
  });

  it("gates resubmission on a 429 until its own timer lifts it", async () => {
    vi.useFakeTimers();
    const ui = mount();
    await chooseMay(ui);
    ui.sent.mockRejectedValueOnce(
      new ApiProblem(
        { type: "https://flyco.dev/problems/request-budget-exhausted", title: "Too Many", status: 429, detail: "the budget named a wait" },
        4_000,
      ),
    );
    await pickSession(ui);
    const fetchBefore = vi.mocked(fetch).mock.calls.length;
    (await ui.findByRole("button", { name: "Resume May session" })).click();
    await vi.waitFor(() =>
      expect(ui.findByRole("button", { name: /Rate limited — retry in 4s/ })).resolves.toBeDefined(),
    );
    // The wait lifts itself — no automatic request is ever issued.
    vi.advanceTimersByTime(4_001);
    await vi.waitFor(() =>
      expect(ui.findByRole("button", { name: "Resume May session" })).resolves.toBeDefined(),
    );
    expect(vi.mocked(fetch).mock.calls.length).toBe(fetchBefore);
  });
  it("keeps the picked codespace account — separate from the model's — on the resume", async () => {
    // The one type the linked Codespaces account offers.
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/machines/catalog") {
        return Promise.resolve(
          new Response(
            JSON.stringify({
              entries: [
                {
                  provider: "codespaces",
                  account: "compute-1",
                  region: "WestEurope",
                  machine_type: "standardLinux32gb",
                  runtime: "vm",
                  os: "linux",
                  free_grant: { kind: "monthly_hours", hours: 20 },
                  capacity: { vcpus: 4, memory_mib: 16384 },
                  lineage: { architecture: "x86_64", family: "codespaces", generation: null },
                  pricing: {
                    kind: "metered",
                    on_demand_hourly: 180000,
                    spot_hourly: null,
                    minimum: null,
                    storage: { kind: "per_gib_hourly", rate: 100 },
                  },
                },
              ],
              pending_accounts: [],
            }),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
        );
      }
      return base!(input, init);
    });
    const ui = mount();
    await chooseMay(ui);

    // Pick the only detent under the codespace form.
    const chip = await ui.findByRole("button", { name: /Choosing/ });
    chip.click();
    (await ui.findByRole("radio", { name: "Codespace" })).click();

    await pickSession(ui);
    const send = await ui.findByRole("button", { name: "Resume May session" });
    send.click();
    await vi.waitFor(() => expect(ui.sent.mock.calls.length).toBe(1));
    const input = ui.sent.mock.calls[0]![0];
    // The machine rides the compute account the user picked — the model
    // stays on its own, and never the other way round.
    expect(input.machine?.providerAccount).toBe("compute-1");
    expect(input.modelAccountId).toBe("acct-gpt");
  });
});
