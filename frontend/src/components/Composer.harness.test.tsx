import { describe, expect, it, vi } from "vitest";
import { render } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import type { Readiness } from "./Readiness";
import Composer from "./Composer";

/**
 * Readiness with one linked agent, so the harness chip is in its linked
 * form: the one docs/ux.md §5 says opens a picker rather than a page.
 */
const singleAccount: Readiness = {
  harness: () => [
    {
      id: "harness-1",
      harness: "claude_code",
      label: "lexo@flyco.dev",
      linked_at_unix: 1_787_000_000,
      expires_at_unix: null,
      models: [],
      usage: { state: "unmetered" as const },
    },
  ],
  compute: () => [],
  ready: () => false,
  models: () => [],
  hasAgent: () => true,
  loading: () => false,
  error: () => undefined,
  refresh: () => Promise.resolve(),
};

const duplicateHarness: Readiness = {
  ...singleAccount,
  harness: () => [
    {
      id: "harness-1",
      harness: "claude_code",
      label: "lexo@flyco.dev",
      linked_at_unix: 1_787_000_000,
      expires_at_unix: null,
      models: [],
      usage: { state: "unmetered" as const },
    },
    {
      id: "harness-2",
      harness: "claude_code",
      label: "team@flyco.dev",
      linked_at_unix: 1_787_000_001,
      expires_at_unix: null,
      models: [],
      usage: { state: "unmetered" as const },
    },
  ],
};

let readiness: Readiness = singleAccount;

vi.mock("./Readiness", () => ({
  useReadiness: (): Readiness => readiness,
}));

function mount() {
  const history = createMemoryHistory();
  history.set({ value: "/", replace: true, scroll: false });
  const result = render(() => (
    <MemoryRouter history={history}>
      <Route path="/" component={() => <Composer onSend={vi.fn(() => Promise.resolve())} />} />
      <Route path="/connect/harness" component={() => <h1>Connect flow</h1>} />
    </MemoryRouter>
  ));
  return { ...result, history };
}

describe("the composer's agent chip", () => {
  it("opens a picker of the linked agents instead of leaving the page", async () => {
    readiness = singleAccount;
    const { findByRole, getByRole, queryByText, history } = mount();

    const chip = await findByRole("button", { name: /Claude Code/ });
    chip.click();

    const picker = getByRole("dialog", { name: /Claude Code/ });
    expect(picker.textContent).not.toContain("Your agents");
    expect(picker.textContent).not.toContain("lexo@flyco.dev");
    expect(getByRole("link", { name: /Connect another agent/ }).getAttribute("href")).toBe(
      "/connect/harness",
    );
    expect(queryByText("Connect flow")).toBeNull();
    expect(history.get()).toBe("/");
  });

  it("lists an agent once however many accounts share its harness", async () => {
    readiness = duplicateHarness;
    const { findByRole, getByRole } = mount();

    const chip = await findByRole("button", { name: /Claude Code/ });
    chip.click();

    const picker = getByRole("dialog", { name: /Claude Code/ });
    // The rows are agents, not accounts — which of the two linked
    // Claude accounts runs the session is the control plane's pick, so
    // neither label is a row here.
    expect(picker.querySelectorAll("li")).toHaveLength(1);
    expect(picker.textContent).not.toContain("lexo@flyco.dev");
    expect(picker.textContent).not.toContain("team@flyco.dev");
  });

  it("renders Antigravity when linked in readiness", async () => {
    readiness = {
      ...singleAccount,
      harness: () => [
        {
          id: "harness-ag",
          harness: "antigravity",
          label: "Gemini API key",
          linked_at_unix: 1_787_000_000,
          expires_at_unix: null,
          models: [],
          usage: { state: "unmetered" as const },
        },
      ],
    };
    const { findByRole } = mount();

    expect(await findByRole("button", { name: /Antigravity/ })).toBeInTheDocument();
  });
});
