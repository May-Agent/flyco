/**
 * The composer's model-account path (docs/ux.md §5): gateway agents —
 * Pi and May — take no native credential, so the composer offers them
 * only while a linked model account can drive them, and the session it
 * starts names that account's id and nothing else.
 */
import { describe, expect, it, vi } from "vitest";
import { render, within } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import { createSignal } from "solid-js";
import Composer from "./Composer";
import type { Readiness } from "./Readiness";
import type {
  HarnessAccountView,
  ModelAccountView,
  ProviderAccountView,
} from "../api/client";
import type { NewSessionInput } from "../api/sessions";
import { rememberRepo } from "../lib/localPreferences";

const CLAUDE_MODELS = [
  {
    id: "sonnet",
    label: "Sonnet",
    description: "Sonnet 5 · Everyday",
    is_default: true,
    efforts: ["low", "medium", "high"],
    default_effort: "medium",
  },
];

const OPENAI_MODELS = [
  {
    id: "gpt-5.3-codex",
    label: "GPT-5.3 Codex",
    description: "GPT-5.3 Codex · Latest",
    is_default: true,
    efforts: ["low", "medium", "high"],
    default_effort: "medium",
  },
];

const XAI_MODELS = [
  {
    id: "grok-4.7",
    label: "Grok 4.7",
    description: "Grok 4.7 · Latest",
    is_default: true,
    efforts: [],
    default_effort: null,
  },
  {
    id: "grok-build-latest",
    label: "Grok Build",
    description: "Grok Build · Build track",
    is_default: false,
    efforts: [],
    default_effort: null,
  },
];

function claude(): HarnessAccountView {
  return {
    id: "harness-1",
    harness: "claude_code",
    label: "me@flyco.dev",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: null,
    models: CLAUDE_MODELS,
    usage: { state: "unmetered" as const },
  };
}

function codex(): HarnessAccountView {
  return {
    id: "harness-3",
    harness: "codex",
    label: "codex-cli",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: null,
    models: OPENAI_MODELS,
    usage: { state: "unmetered" as const },
  };
}

function devin(): HarnessAccountView {
  return {
    id: "harness-2",
    harness: "devin",
    label: "Devin org",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: null,
    models: CLAUDE_MODELS,
    usage: { state: "unmetered" as const },
  };
}

function chatgpt(id = "acct-gpt"): ModelAccountView {
  return {
    id,
    provider: "openai",
    label: "me@chatgpt",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: 1_787_003_600,
    harnesses: ["claude_code", "codex", "pi", "may"],
    models: OPENAI_MODELS,
  };
}

function grok(id = "acct-grok"): ModelAccountView {
  return {
    id,
    provider: "xai",
    label: "@lexo",
    linked_at_unix: 1_787_000_000,
    expires_at_unix: 1_787_003_600,
    harnesses: ["claude_code", "pi", "may"],
    models: XAI_MODELS,
  };
}

const compute: ProviderAccountView = {
  id: "compute-1",
  kind: "codespaces",
  label: "GitHub",
  linked_at_unix: 1_787_000_000,
};

/** The readiness each test shapes: accessors read the given lists. */
function fixture(
  accounts: HarnessAccountView[],
  models: ModelAccountView[] | (() => ModelAccountView[]),
): Readiness {
  const read = typeof models === "function" ? models : () => models;
  return {
    harness: () => accounts,
    compute: () => [compute],
    models: read,
    hasAgent: () => true,
    ready: () => true,
    loading: () => false,
    error: () => undefined,
    refresh: () => Promise.resolve(),
  };
}

let readiness: Readiness = fixture([claude()], []);

vi.mock("./Readiness", () => ({
  useReadiness: (): Readiness => readiness,
}));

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
  return { ...result, history, sent };
}

async function send(
  ui: ReturnType<typeof mount>,
): Promise<NewSessionInput> {
  const before = ui.sent.mock.calls.length;
  const box = await ui.findByLabelText("Describe a task");
  (box as HTMLTextAreaElement).value = "audit the relay";
  box.dispatchEvent(new Event("input", { bubbles: true }));
  (await ui.findByRole("button", { name: "Start session" })).click();
  await vi.waitFor(() => expect(ui.sent.mock.calls.length).toBeGreaterThan(before));
  return ui.sent.mock.calls[ui.sent.mock.calls.length - 1]![0];
}

describe("the composer on model accounts", () => {
  it("offers gateway agents a model-only user can drive, bound by default", async () => {
    readiness = fixture([], [grok()]);
    const ui = mount();

    // First compatible agent+account wins with no pick made: the chip
    // names the agent, the account chip the vendor.
    expect(await ui.findByRole("button", { name: "Claude Code" })).toBeInTheDocument();
    expect(ui.getByRole("button", { name: "Grok" })).toBeInTheDocument();

    const input = await send(ui);
    expect(input.harness).toBe("claude_code");
    expect(input.modelAccountId).toBe("acct-grok");
    expect(input.model?.model).toBe("grok-4.7");
  });

  it("keeps the same account when the pick moves Claude → Pi → May", async () => {
    readiness = fixture([claude()], [grok()]);
    const ui = mount();

    // Explicitly on the account for claude, then move to Pi.
    const accountChip = await ui.findByRole("button", { name: /Agent account|Grok/ });
    accountChip.click();
    ui.getByRole("button", { name: "Grok @lexo" }).click();

    // Pick the non-default model — the pick must ride along on both
    // harness switches since the same account stays bound.
    (await ui.findByRole("button", { name: /Grok 4\.7/ })).click();
    ui.getByRole("option", { name: /^Grok Build/ }).click();

    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: /^Pi/ }).click();

    let input = await send(ui);
    expect(input.harness).toBe("pi");
    expect(input.modelAccountId).toBe("acct-grok");
    expect(input.model?.model).toBe("grok-build-latest");

    (await ui.findByRole("button", { name: /^Pi/ })).click();
    ui.getByRole("button", { name: /^May/ }).click();
    input = await send(ui);
    expect(input.harness).toBe("may");
    expect(input.modelAccountId).toBe("acct-grok");
    expect(input.model?.model).toBe("grok-build-latest");
  });

  it("drops a bound account without a trace when the agent goes native-only", async () => {
    readiness = fixture([claude(), devin()], [grok()]);
    const ui = mount();

    const accountChip = await ui.findByRole("button", { name: /Agent account|Grok/ });
    accountChip.click();
    ui.getByRole("button", { name: /^Grok/ }).click();
    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: "Devin" }).click();

    const input = await send(ui);
    expect(input.harness).toBe("devin");
    expect("modelAccountId" in input).toBe(false);
  });

  it("carries no model_account_id for a native-only pick", async () => {
    readiness = fixture([claude()], [chatgpt()]);
    const ui = mount();

    const input = await send(ui);
    expect(input.harness).toBe("claude_code");
    expect("modelAccountId" in input).toBe(false);
  });

  it("uses the account's own catalog for a gateway agent", async () => {
    readiness = fixture([claude()], [chatgpt()]);
    const ui = mount();

    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: /^Pi/ }).click();

    // The model chip reads the account's catalog, not Claude's.
    const chip = await ui.findByRole("button", { name: /GPT-5.3 Codex/ });
    expect(chip).toBeInTheDocument();

    const input = await send(ui);
    expect(input.harness).toBe("pi");
    expect(input.modelAccountId).toBe("acct-gpt");
    expect(input.model?.model).toBe("gpt-5.3-codex");
  });

  it("does not offer a gateway agent no account can drive", async () => {
    readiness = fixture([claude()], [grok()]);
    const ui = mount();

    (await ui.findByRole("button", { name: "Claude Code" })).click();
    const picker = ui.getByRole("dialog", { name: /Claude Code/ });
    // Devin is linked by nobody and no account names it — it is not a row.
    expect(picker.textContent).not.toContain("Devin");
    expect(picker.textContent).toContain("Pi");
    expect(picker.textContent).toContain("May");
  });

  it("clears an explicit native pick when the agent becomes Pi", async () => {
    readiness = fixture([claude()], [grok()]);
    const ui = mount();

    // Pin the native credential, then move the agent to Pi — the native
    // pick is invalid there, so the composer falls back to the account.
    (await ui.findByRole("button", { name: "Agent account" })).click();
    within(ui.getByRole("dialog", { name: "Agent account" }))
      .getByRole("button", { name: /Agent account/ })
      .click();

    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: /^Pi/ }).click();

    const input = await send(ui);
    expect(input.harness).toBe("pi");
    expect(input.modelAccountId).toBe("acct-grok");
  });

  it("returns to the native account when an implicit gateway pick moves to linked Codex", async () => {
    // Codex has a native login; Grok can only drive Claude/Pi/May. The
    // default agent resolves to Codex-native, so pin Claude on the
    // account first, then move to Codex: the implicit Grok pick cannot
    // follow, and the send must carry no account id.
    readiness = fixture([codex()], [grok()]);
    const ui = mount();

    (await ui.findByRole("button", { name: "Codex" })).click();
    ui.getByRole("button", { name: "Claude Code" }).click();

    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: "Codex" }).click();

    const input = await send(ui);
    expect(input.harness).toBe("codex");
    expect("modelAccountId" in input).toBe(false);
  });

  it("blocks the send when a refresh strips the picked account's capability", async () => {
    const [models, setModels] = createSignal([grok()]);
    readiness = fixture([claude()], models);
    const ui = mount();

    const accountChip = await ui.findByRole("button", { name: /Agent account|Grok/ });
    accountChip.click();
    ui.getByRole("button", { name: /^Grok/ }).click();
    (await ui.findByRole("button", { name: "Claude Code" })).click();
    ui.getByRole("button", { name: /^Pi/ }).click();

    // The account is still linked, but a refresh dropped "pi" and
    // "claude_code" from its harnesses — the previous pick must not
    // ride along on the send.
    setModels([{ ...grok(), harnesses: ["may"] }]);

    const sendButton = (await ui.findByRole("button", {
      name: /model account is gone/,
    })) as HTMLButtonElement;
    expect(sendButton.disabled).toBe(true);
    expect(ui.sent).not.toHaveBeenCalled();
  });

  it("blocks the send when the picked account vanishes until reselected", async () => {
    const [models, setModels] = createSignal([grok()]);
    readiness = fixture([claude()], models);
    const ui = mount();

    const accountChip = await ui.findByRole("button", { name: /Agent account|Grok/ });
    accountChip.click();
    ui.getByRole("button", { name: /^Grok/ }).click();

    setModels([]);

    const sendButton = (await ui.findByRole("button", {
      name: /model account is gone/,
    })) as HTMLButtonElement;
    expect(sendButton.disabled).toBe(true);
  });

  it("offers a ChatGPT projection once — the native row, not a second gateway row", async () => {
    // The codex row projects the shared grant: the source popover lists
    // the grant once, as the "ChatGPT" native row — the same account
    // never reappears as a gateway source.
    readiness = fixture([{ ...codex(), model_account_id: "acct-gpt" }], [chatgpt()]);
    const ui = mount();

    const chip = await ui.findByRole("button", { name: "ChatGPT" });
    chip.click();
    const dialog = ui.getByRole("dialog", { name: "ChatGPT" });
    const chatgptRows = within(dialog)
      .getAllByRole("button")
      .filter((button) => button.textContent?.includes("ChatGPT"));
    expect(chatgptRows).toHaveLength(1);
    expect(within(chatgptRows[0]!).getByText("codex-cli")).toBeInTheDocument();
    // The shared account is filtered from the gateway rows — its label
    // never appears under a second source.
    expect(dialog.textContent).not.toContain("me@chatgpt");

    const input = await send(ui);
    expect(input.harness).toBe("codex");
    expect("modelAccountId" in input).toBe(false);
  });

  it("lets the same ChatGPT subscription drive Claude as a gateway source", async () => {
    // The grant Codex projects is still an ordinary model account —
    // Claude's source popover offers it like any subscription.
    readiness = fixture([claude(), { ...codex(), model_account_id: "acct-gpt" }], [chatgpt()]);
    const ui = mount();

    const chip = await ui.findByRole("button", { name: "Agent account" });
    chip.click();
    ui.getByRole("button", { name: /ChatGPT.*me@chatgpt/ }).click();

    const input = await send(ui);
    expect(input.harness).toBe("claude_code");
    expect(input.modelAccountId).toBe("acct-gpt");
  });

  it("merges a projected catalog's extra models into the native pick, billed to the account", async () => {
    // The shared account's catalog knows a model the native row does
    // not: the native source offers it merged in, and choosing it
    // attaches the account to the session.
    const wider = {
      ...chatgpt(),
      models: [
        ...OPENAI_MODELS,
        {
          id: "gpt-5.4-pro",
          label: "GPT-5.4 Pro",
          description: "GPT-5.4 Pro",
          is_default: false,
          efforts: [],
          default_effort: null,
        },
      ],
    };
    readiness = fixture([{ ...codex(), model_account_id: "acct-gpt" }], [wider]);
    const ui = mount();

    // The extra is a row on the model chip under the native source —
    // behind the effort step the chip opens on for an efforts-carrying
    // default.
    const chip = await ui.findByRole("button", { name: /GPT-5.3 Codex/ });
    chip.click();
    (await ui.findByRole("button", { name: "Choose a model" })).click();
    (await ui.findByRole("option", { name: /GPT-5.4 Pro/ })).click();

    const input = await send(ui);
    expect(input.harness).toBe("codex");
    expect(input.modelAccountId).toBe("acct-gpt");
    expect(input.model?.model).toBe("gpt-5.4-pro");
  });
});
