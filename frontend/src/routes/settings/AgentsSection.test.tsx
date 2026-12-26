/**
 * Settings → Agents, the codex row's three credential shapes: an own
 * credential relinks and unlinks, an ordinary `ChatGPT` projection is
 * managed under Models, and a `native_only` projection — the dual-linked
 * user's second grant — unlinks without offering a relink that would
 * land on the shared slot.
 */
import { render } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { HarnessAccountView, ModelAccountView } from "../../api/client";
import { ReadinessProvider } from "../../components/Readiness";
import AgentsSection from "./AgentsSection";

const { api } = vi.hoisted(() => ({
  api: {
    listHarnessAccounts: vi.fn(),
    listModelAccounts: vi.fn(),
    listLlmUsage: vi.fn(),
    linkHarnessAccount: vi.fn(),
    unlinkHarnessAccount: vi.fn(),
    startModelOauth: vi.fn(),
    pollModelOauth: vi.fn(),
  },
}));

vi.mock("../../api/client", async () => {
  const actual = await vi.importActual<typeof import("../../api/client")>(
    "../../api/client",
  );
  return {
    ...actual,
    listHarnessAccounts: api.listHarnessAccounts,
    listModelAccounts: api.listModelAccounts,
    listLlmUsage: api.listLlmUsage,
    linkHarnessAccount: api.linkHarnessAccount,
    unlinkHarnessAccount: api.unlinkHarnessAccount,
    startModelOauth: api.startModelOauth,
    pollModelOauth: api.pollModelOauth,
  };
});

const SHARED: ModelAccountView = {
  id: "acct-shared",
  provider: "openai",
  label: "me@chatgpt",
  linked_at_unix: 1_787_000_000,
  expires_at_unix: 1_787_003_600,
  harnesses: ["codex"],
  models: [],
};

function codex(model_account_id?: string): HarnessAccountView {
  return {
    id: "harness-codex",
    harness: "codex",
    label: "codex",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: null,
    ...(model_account_id !== undefined ? { model_account_id } : {}),
    models: [],
    usage: { state: "unmetered" as const },
  };
}

function mount() {
  const history = createMemoryHistory();
  history.set({ value: "/settings", replace: true, scroll: false });
  return render(() => (
    <MemoryRouter history={history}>
      <Route
        path="/settings"
        component={() => (
          <ReadinessProvider enabled={() => true}>
            <AgentsSection />
          </ReadinessProvider>
        )}
      />
    </MemoryRouter>
  ));
}

beforeEach(() => {
  vi.clearAllMocks();
  api.listHarnessAccounts.mockResolvedValue([]);
  api.listModelAccounts.mockResolvedValue([]);
  api.listLlmUsage.mockResolvedValue([]);
  api.linkHarnessAccount.mockResolvedValue(undefined);
  api.unlinkHarnessAccount.mockResolvedValue(undefined);
  api.startModelOauth.mockResolvedValue({});
  api.pollModelOauth.mockReturnValue(new Promise(() => undefined));
});

describe("AgentsSection", () => {
  it("points an ordinary ChatGPT projection at Manage in Models", async () => {
    api.listHarnessAccounts.mockResolvedValue([codex("acct-shared")]);
    api.listModelAccounts.mockResolvedValue([SHARED]);
    const ui = mount();

    expect(
      await ui.findByRole("link", { name: "Manage in Models" }),
    ).toBeInTheDocument();
    expect(ui.queryByRole("button", { name: "Relink" })).not.toBeInTheDocument();
    expect(ui.queryByRole("button", { name: "Unlink" })).not.toBeInTheDocument();
  });

  it("keeps Unlink but hides Relink on a native-only ChatGPT grant", async () => {
    // The dual-linked user: the codex row projects the *other* grant —
    // one the ordinary models list never names. The row is still the
    // user's own grant to remove; a relink would not replace it.
    api.listHarnessAccounts.mockResolvedValue([codex("acct-native")]);
    api.listModelAccounts.mockResolvedValue([SHARED]);
    const ui = mount();

    expect(
      await ui.findByRole("button", { name: "Unlink" }),
    ).toBeInTheDocument();
    expect(ui.queryByRole("button", { name: "Relink" })).not.toBeInTheDocument();
    expect(
      ui.queryByRole("link", { name: "Manage in Models" }),
    ).not.toBeInTheDocument();
  });

  it("relinks and unlinks a credential of the agent's own", async () => {
    api.listHarnessAccounts.mockResolvedValue([codex()]);
    api.listModelAccounts.mockResolvedValue([SHARED]);
    const ui = mount();

    expect(
      await ui.findByRole("button", { name: "Relink" }),
    ).toBeInTheDocument();
    expect(await ui.findByRole("button", { name: "Unlink" })).toBeInTheDocument();
  });

  it("opens the API-key page straight from a projected row — no device sign-in", async () => {
    api.listHarnessAccounts.mockResolvedValue([codex("acct-shared")]);
    api.listModelAccounts.mockResolvedValue([SHARED]);
    const ui = mount();

    (await ui.findByRole("button", { name: "Use API key" })).click();

    // The key form is the first thing shown: no device-code page, no
    // vendor sign-in request at all.
    expect(await ui.findByLabelText("OpenAI API key")).toBeInTheDocument();
    expect(api.startModelOauth).not.toHaveBeenCalled();
    expect(ui.queryByText(/device/i)).not.toBeInTheDocument();
  });

  it("opens the API-key page directly on a key row's Relink", async () => {
    api.listHarnessAccounts.mockResolvedValue([codex()]);
    api.listModelAccounts.mockResolvedValue([]);
    const ui = mount();

    (await ui.findByRole("button", { name: "Relink" })).click();

    expect(await ui.findByLabelText("OpenAI API key")).toBeInTheDocument();
    expect(api.startModelOauth).not.toHaveBeenCalled();
  });
});
