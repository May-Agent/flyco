import { render, waitFor, within } from "@solidjs/testing-library";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelAccountView, ModelOauthStart } from "../../api/client";
import ModelsSection from "./ModelsSection";

const { api } = vi.hoisted(() => ({
  api: {
    listModelAccounts: vi.fn(),
    startModelOauth: vi.fn(),
    pollModelOauth: vi.fn(),
    unlinkModelAccount: vi.fn(),
  },
}));

vi.mock("../../api/client", async () => {
  const actual = await vi.importActual<typeof import("../../api/client")>("../../api/client");
  return {
    ...actual,
    listModelAccounts: api.listModelAccounts,
    startModelOauth: api.startModelOauth,
    pollModelOauth: api.pollModelOauth,
    unlinkModelAccount: api.unlinkModelAccount,
  };
});

const CHATGPT: ModelAccountView = {
  id: "11111111-2222-4333-8444-555555555555",
  provider: "openai",
  label: "me@lexo.cool",
  linked_at_unix: 1_787_000_000,
  expires_at_unix: 1_787_003_600,
};

const START: ModelOauthStart = {
  attempt_id: "99999999-8888-4777-8666-555555555555",
  user_code: "FLYC-8QK2",
  verification_url: "https://auth.openai.com/codex/device",
  verification_url_complete: null,
  interval_seconds: 5,
  expires_at_unix: Math.floor(Date.now() / 1000) + 900,
};

beforeEach(() => {
  vi.clearAllMocks();
  api.listModelAccounts.mockResolvedValue([]);
  api.pollModelOauth.mockReturnValue(new Promise(() => undefined));
  api.unlinkModelAccount.mockResolvedValue(undefined);
});

describe("ModelsSection", () => {
  it("lists ChatGPT and Grok as independent providers", async () => {
    const { findAllByRole, findByRole, getByText } = render(() => <ModelsSection />);

    expect(await findByRole("heading", { level: 2, name: "Models" })).toBeInTheDocument();
    expect(getByText("ChatGPT")).toBeInTheDocument();
    expect(getByText("Grok")).toBeInTheDocument();
    const connect = await findAllByRole("button", { name: "Connect" });
    expect(connect).toHaveLength(2);
    expect(connect[0]).toBeInTheDocument();
  });

  it("shows retry and no connect controls when the accounts read fails", async () => {
    api.listModelAccounts.mockRejectedValueOnce(new Error("Accounts unavailable"));
    const { findByRole, queryAllByRole } = render(() => <ModelsSection />);

    expect(await findByRole("button", { name: "Retry" })).toBeInTheDocument();
    expect(queryAllByRole("button", { name: "Connect" })).toHaveLength(0);
  });

  it("shows the linked subscription without exposing it as a harness account", async () => {
    api.listModelAccounts.mockResolvedValue([CHATGPT]);
    const { findByText, getByRole, getByText } = render(() => <ModelsSection />);

    expect(await findByText("me@lexo.cool")).toBeInTheDocument();
    expect(getByText("Linked")).toBeInTheDocument();
    expect(getByRole("button", { name: "Relink" })).toBeInTheDocument();
    expect(getByRole("button", { name: "Unlink" })).toBeInTheDocument();
  });

  it("starts the device sign-in in place and shows the code it is given", async () => {
    api.startModelOauth.mockResolvedValue(START);
    const { findAllByRole, findByRole, findByText, getAllByRole, getByRole } = render(() => (
      <ModelsSection />
    ));

    await findByRole("heading", { level: 2, name: "Models" });
    const connect = await findAllByRole("button", { name: "Connect" });
    connect[0]?.click();

    expect(await findByRole("heading", { level: 1, name: "Link ChatGPT" })).toBeInTheDocument();
    expect(api.startModelOauth).toHaveBeenCalledWith("openai");
    expect(await findByText("FLYC-8QK2")).toBeInTheDocument();
    expect(getByRole("link", { name: "Open auth.openai.com/codex/device" })).toHaveAttribute(
      "href",
      "https://auth.openai.com/codex/device",
    );
    expect(getAllByRole("button", { name: "Copy code" })).toHaveLength(1);
  });

  it("asks before unlinking and then removes the credential", async () => {
    api.listModelAccounts.mockResolvedValue([CHATGPT]);
    const { findByRole, getByRole } = render(() => <ModelsSection />);

    (await findByRole("button", { name: "Unlink" })).click();
    const dialog = getByRole("alertdialog", { name: "Unlink me@lexo.cool?" });
    within(dialog).getByRole("button", { name: "Unlink" }).click();

    await waitFor(() => expect(api.unlinkModelAccount).toHaveBeenCalledWith(CHATGPT.id));
  });
});
