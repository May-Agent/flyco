import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import Composer from "./Composer";
import type { NewSessionInput } from "../api/sessions";
import { ReadinessProvider } from "./Readiness";
import { rememberRepo } from "../lib/localPreferences";

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

/**
 * The composer under the same two providers it has on the home page: a
 * router, because the missing-prerequisite chips are links, and readiness,
 * because every chip reads what is linked. The control plane behind both
 * is the in-memory one from src/test/setup.ts.
 */
function mount(sent = vi.fn(() => Promise.resolve())) {
  const history = createMemoryHistory();
  history.set({ value: "/", replace: true, scroll: false });
  return {
    ...render(() => (
      <MemoryRouter history={history}>
        <Route
          path="/"
          component={() => (
            <ReadinessProvider enabled={() => true}>
              <Composer onSend={sent} />
            </ReadinessProvider>
          )}
        />
      </MemoryRouter>
    )),
    sent,
  };
}

describe("Composer", () => {
  it("asks for repositories while none is chosen", async () => {
    const { findByRole, queryByText } = mount();

    expect(
      await findByRole("button", { name: /Select repositories/ }),
    ).toBeInTheDocument();
    // No branch picker anywhere: a branch is a fact about one repository,
    // and there is no repository yet to have one.
    expect(queryByText("Default branch")).not.toBeInTheDocument();
  });

  it("names the chosen repository, and its branch inside the picker", async () => {
    // The most recent repository is preselected, which is how a returning
    // user lands on the page with one already chosen.
    rememberRepo("octocat/hello-world");
    const { findByRole } = mount();

    const chip = await findByRole("button", { name: /octocat\/hello-world/ });
    chip.click();

    // The picked row's branch is read as soon as it is known, so the picker
    // names it rather than saying "Default branch".
    expect(await findByRole("button", { name: "main" })).toBeInTheDocument();
  });

  it("defers RepoChip fetch until opened and debounces repository search by 250ms", async () => {
    vi.useFakeTimers();
    const repoQueries: string[] = [];
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/github/repos") {
        repoQueries.push(url.searchParams.get("q") ?? "");
        return Promise.resolve(
          new Response(JSON.stringify([{ slug: "octocat/hello-world", private: false }]), {
            status: 200,
            headers: { "content-type": "application/json" },
          }),
        );
      }
      return base!(input, init);
    });

    const { getByRole, getByLabelText } = mount();
    await vi.advanceTimersByTimeAsync(100);
    // Deferred until the popover opens.
    expect(repoQueries).toEqual([]);

    fireEvent.click(getByRole("button", { name: /Select repositories/ }));
    await vi.advanceTimersByTimeAsync(0);
    expect(repoQueries).toEqual([""]);

    const search = getByLabelText("Search your repositories");
    fireEvent.input(search, { target: { value: "f" } });
    fireEvent.input(search, { target: { value: "fl" } });
    fireEvent.input(search, { target: { value: "fly" } });

    await vi.advanceTimersByTimeAsync(249);
    expect(repoQueries).toEqual([""]);
    await vi.advanceTimersByTimeAsync(1);
    await Promise.resolve();
    expect(repoQueries).toEqual(["", "fly"]);
  });

  it("guards Enter-key double-submit while sending is in flight", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/harness-accounts") {
        return Promise.resolve(
          new Response(
            JSON.stringify([
              {
                id: "h-1",
                harness: "claude_code",
                label: "claude",
                linked_at_unix: 1,
                expires_at_unix: null,
                models: [],
                usage: { state: "unmetered" },
              },
            ]),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
        );
      }
      if (url.pathname === "/v1/providers") {
        return Promise.resolve(
          new Response(
            JSON.stringify([{ id: "p-1", kind: "aws", label: "AWS", linked_at_unix: 1 }]),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
        );
      }
      return base!(input, init);
    });

    rememberRepo("octocat/hello-world");
    let resolveSend!: () => void;
    const onSend = vi.fn(
      () =>
        new Promise<void>((resolve) => {
          resolveSend = resolve;
        }),
    );

    const history = createMemoryHistory();
    history.set({ value: "/", replace: true, scroll: false });
    const { findByRole, getByLabelText } = render(() => (
      <MemoryRouter history={history}>
        <Route
          path="/"
          component={() => (
            <ReadinessProvider enabled={() => true}>
              <Composer onSend={onSend} />
            </ReadinessProvider>
          )}
        />
      </MemoryRouter>
    ));

    const field = getByLabelText("Describe a task") as HTMLTextAreaElement;
    fireEvent.input(field, { target: { value: "Build it" } });
    await vi.waitFor(async () => expect(await findByRole("button", { name: "Start session" })).toBeEnabled());

    fireEvent.keyDown(field, { key: "Enter" });
    expect(field).toBeDisabled();
    fireEvent.keyDown(field, { key: "Enter" });
    expect(onSend).toHaveBeenCalledTimes(1);

    resolveSend();
  });
});

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

/** A linked Codespaces account and the one type it offers. */
function computeFixture(accountId: string, entries: object[]) {
  const base = vi.mocked(fetch).getMockImplementation();
  vi.mocked(fetch).mockImplementation((input, init) => {
    const url = new URL(String(input instanceof Request ? input.url : input));
    if (url.pathname === "/v1/providers") {
      return Promise.resolve(
        jsonResponse([
          {
            id: accountId,
            kind: "codespaces",
            label: "GitHub",
            linked_at_unix: 1_787_000_000,
          },
        ]),
      );
    }
    if (url.pathname === "/v1/machines/catalog") {
      return Promise.resolve(jsonResponse({ entries, pending_accounts: [] }));
    }
    return base!(input, init);
  });
}

function codespaceEntry(account: string, machineType: string) {
  return {
    provider: "codespaces",
    account,
    region: "WestEurope",
    machine_type: machineType,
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
  };
}

describe("the composer's machine pick", () => {
  it("blocks the send when the picked account is no longer linked", async () => {
    // The catalog still offers the entry, but the account it rides is
    // gone from what is linked — the machine the user picked cannot be
    // started, and nothing may substitute for it.
    computeFixture("acct-live", [codespaceEntry("acct-gone", "standardLinux32gb")]);
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/harness-accounts") {
        return Promise.resolve(
          jsonResponse([
            {
              id: "h-1",
              harness: "claude_code",
              label: "claude",
              linked_at_unix: 1,
              expires_at_unix: null,
              models: [],
              usage: { state: "unmetered" },
            },
          ]),
        );
      }
      return base!(input, init);
    });
    const sent = vi.fn(() => Promise.resolve());
    const { findByRole } = mount(sent);

    const chip = await findByRole("button", { name: /Choosing/ });
    chip.click();
    (await findByRole("radio", { name: "Codespace" })).click();

    const send = await findByRole("button", { name: "Choose an available machine" });
    send.click();
    // The button is the blocker itself: the pick survived the pick, but
    // send refuses it.
    expect(send).toBeDisabled();
    expect(sent).not.toHaveBeenCalled();
  });

  it("keeps the explicit pick's account — and the model's separate one — on the sent session", async () => {
    computeFixture("acct-gh", [codespaceEntry("acct-gh", "standardLinux32gb")]);
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/github/repos") {
        return Promise.resolve(
          jsonResponse([{ slug: "octocat/hello-world", private: false }]),
        );
      }
      if (url.pathname === "/v1/harness-accounts") {
        return Promise.resolve(
          jsonResponse([
            {
              id: "h-1",
              harness: "claude_code",
              label: "claude",
              linked_at_unix: 1,
              expires_at_unix: null,
              models: [],
              usage: { state: "unmetered" },
            },
          ]),
        );
      }
      if (url.pathname === "/v1/model-accounts") {
        return Promise.resolve(
          jsonResponse([
            {
              id: "acct-gpt",
              provider: "openai",
              label: "chatgpt",
              linked_at_unix: 1,
              expires_at_unix: null,
              harnesses: ["claude_code"],
              models: [
                {
                  id: "gpt-5",
                  label: "gpt-5",
                  description: "gpt-5",
                  is_default: true,
                  efforts: [],
                  default_effort: null,
                },
              ],
            },
          ]),
        );
      }
      return base!(input, init);
    });
    rememberRepo("octocat/hello-world");
    const sent = vi.fn((_: NewSessionInput) => Promise.resolve());
    const { findByRole, getByLabelText } = mount(sent);

    const chip = await findByRole("button", { name: /Choosing/ });
    chip.click();
    (await findByRole("radio", { name: "Codespace" })).click();
    // The model account is a separate pick from the compute one.
    const source = await findByRole("button", { name: "Agent account" });
    source.click();
    (await findByRole("button", { name: /ChatGPT|chatgpt/ })).click();

    const prompt = getByLabelText("Describe a task");
    fireEvent.input(prompt, { target: { value: "fix it" } });
    const send = await findByRole("button", { name: "Start session" });
    send.click();
    await vi.waitFor(() => expect(sent.mock.calls).toHaveLength(1));
    const input = sent.mock.calls[0]![0];
    expect(input.machine?.providerAccount).toBe("acct-gh");
    expect(input.modelAccountId).toBe("acct-gpt");
  });
});
