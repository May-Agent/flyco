import { describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@solidjs/testing-library";
import {
  MemoryRouter,
  Navigate,
  Route,
  createMemoryHistory,
} from "@solidjs/router";
import AppShell from "../components/AppShell";
import Login from "../routes/Login";
import AuthComplete from "../routes/AuthComplete";
import CliAuthorize from "../routes/CliAuthorize";
import Home from "../routes/Home";
import Welcome from "../routes/Welcome";
import { ConnectCompute, ConnectHarness, ConnectModels } from "../routes/connect/Connect";
import ConnectReturn from "../routes/connect/Return";
import SessionDetail from "../routes/SessionDetail";
import SettingsLayout from "../routes/settings/SettingsLayout";
import AgentsSection from "../routes/settings/AgentsSection";
import ModelsSection from "../routes/settings/ModelsSection";
import ApiKeysSection from "../routes/settings/ApiKeysSection";
import PreferencesSection from "../routes/settings/PreferencesSection";
import ComputeSection from "../routes/settings/ComputeSection";
import ToolsSection from "../routes/settings/ToolsSection";
import McpCatalog from "../routes/settings/McpCatalog";
import SkillCatalog from "../routes/settings/SkillCatalog";
import InstructionsSection from "../routes/settings/InstructionsSection";
import AccountSection from "../routes/settings/AccountSection";
import NotFound from "../routes/NotFound";
import { HOST_ENROLL_COMMAND } from "./setup";
import { command, json, postedTo, route, type } from "../components/flow/testSupport";
import { rememberProviderOauthAttempt } from "../api/auth";
import { consumePostLoginPath } from "../lib/postLoginPath";
import { clearSessionToken, getSessionToken, setSessionToken } from "../lib/session";
import { dismissWelcome } from "../lib/localPreferences";

const CLI_ATTEMPT = "11111111-2222-4333-8444-555555555555";

/**
 * Renders the same route tree as src/main.tsx, starting at a given path.
 *
 * Uses `MemoryRouter` with a fresh, per-call history instead of the
 * browser-history-backed `Router`: jsdom exposes a single real
 * `window.location` shared by the whole test file, so a `Router url={...}`
 * prop only ever takes effect once per file. A dedicated in-memory history
 * per render keeps each test's navigation fully isolated.
 */
function renderAt(url: string, signedIn = true, seenWelcome = true) {
  clearSessionToken();
  if (signedIn) {
    setSessionToken("fs_route_test");
  }
  // Every route test but the welcome one starts from a browser that has
  // already been through the first run; otherwise `/` redirects there.
  if (seenWelcome) {
    dismissWelcome();
  }
  const history = createMemoryHistory();
  history.set({ value: url, replace: true, scroll: false });
  return render(() => (
    <MemoryRouter history={history} root={AppShell}>
      <Route path="/login" component={Login} />
      <Route path="/auth/complete" component={AuthComplete} />
      <Route path="/cli/authorize" component={CliAuthorize} />
      <Route path="/" component={Home} />
      <Route path="/welcome" component={Welcome} />
      <Route path="/connect/harness" component={ConnectHarness} />
      <Route path="/connect/compute" component={ConnectCompute} />
      <Route path="/connect/models" component={ConnectModels} />
      <Route path="/connect/return" component={ConnectReturn} />
      <Route path="/sessions/:id" component={SessionDetail} />
      <Route path="/settings" component={SettingsLayout}>
        <Route
          path="/"
          component={() => <Navigate href="/settings/agents" />}
        />
        <Route path="/agents" component={AgentsSection} />
        <Route path="/models" component={ModelsSection} />
        <Route path="/compute" component={ComputeSection} />
        <Route path="/tools" component={ToolsSection} />
        <Route path="/tools/mcp-catalog" component={McpCatalog} />
        <Route path="/tools/skill-catalog" component={SkillCatalog} />
        <Route path="/instructions" component={InstructionsSection} />
        <Route path="/api-keys" component={ApiKeysSection} />
        <Route path="/preferences" component={PreferencesSection} />
        <Route path="/account" component={AccountSection} />
      </Route>
      <Route path="*404" component={NotFound} />
    </MemoryRouter>
  ));
}

describe("route smoke tests", () => {
  it("renders /login with the sign-in call to action", () => {
    const { getByText } = renderAt("/login", false);
    expect(getByText("Sign in with GitHub")).toBeInTheDocument();
  });

  it("redirects a signed-out first visit to GitHub sign-in without calling protected APIs", async () => {
    const { findByText, queryByRole } = renderAt("/", false);

    expect(await findByText("Sign in with GitHub")).toBeInTheDocument();
    expect(queryByRole("heading", { level: 1 })?.textContent).not.toContain(
      "What should we build",
    );
    // The one call allowed before anyone signs in is the public config
    // read that hands the login page its Turnstile sitekey.
    expect(vi.mocked(fetch).mock.calls.map(([input]) => String(input))).toEqual(
      [expect.stringContaining("/v1/config")],
    );
  });

  it("restores the protected destination after sign-in", async () => {
    const { findByText } = renderAt("/sessions/abc-123?panel=terminal", false);

    expect(await findByText("Sign in with GitHub")).toBeInTheDocument();
    expect(consumePostLoginPath()).toBe("/sessions/abc-123?panel=terminal");
  });

  it("redirects a signed-in visitor away from /login", async () => {
    const { findByText } = renderAt("/login");

    expect(await findByText("Welcome back, octocat")).toBeInTheDocument();
  });

  it("clears a rejected session and returns to sign-in", async () => {
    vi.mocked(fetch).mockResolvedValue(
      new Response(
        JSON.stringify({
          type: "https://flyco.dev/problems/invalid-credential",
          title: "Unauthorized",
          status: 401,
          detail: "the session expired",
        }),
        {
          status: 401,
          headers: { "content-type": "application/problem+json" },
        },
      ),
    );
    const { findByText } = renderAt("/");

    expect(await findByText("Sign in with GitHub")).toBeInTheDocument();
    expect(localStorage.getItem("flyco.session_token")).toBeNull();
  });

  it("renders /auth/complete as an explicit error state without a fragment", () => {
    window.history.replaceState(null, "", "/auth/complete");
    const { getByRole } = renderAt("/auth/complete", false);
    expect(getByRole("alert")).toBeInTheDocument();
  });

  it("exchanges #code and #state on /auth/complete when sessionStorage state matches and scrubs hash", async () => {
    sessionStorage.setItem(
      "flyco.github_oauth_pending",
      JSON.stringify({ state: "gh_matching_state", codeVerifier: "verifier-123" }),
    );
    window.history.replaceState(
      null,
      "",
      "/auth/complete#code=gh_code_1&state=gh_matching_state",
    );
    route(
      (path, method) => method === "POST" && path === "/v1/auth/github/exchange",
      () => json({ token: "fs_exchanged_session" }),
    );

    const { findByText } = renderAt("/auth/complete", false);

    expect(await findByText("Welcome back, octocat")).toBeInTheDocument();
    expect(window.location.hash).toBe("");
    expect(getSessionToken()).toBe("fs_exchanged_session");
    expect(postedTo("/v1/auth/github/exchange")).toEqual({
      code: "gh_code_1",
      state: "gh_matching_state",
      code_verifier: "verifier-123",
    });
  });

  it("rejects /auth/complete login CSRF when state does not match sessionStorage", async () => {
    sessionStorage.setItem(
      "flyco.github_oauth_pending",
      JSON.stringify({ state: "gh_expected", codeVerifier: "verifier-123" }),
    );
    window.history.replaceState(
      null,
      "",
      "/auth/complete#code=attacker_code&state=gh_attacker",
    );
    const exchangeCalled = vi.fn();
    route(
      (path, method) => method === "POST" && path === "/v1/auth/github/exchange",
      () => {
        exchangeCalled();
        return json({ token: "fs_should_not_happen" });
      },
    );

    const { findByRole } = renderAt("/auth/complete", false);

    expect(await findByRole("alert")).toHaveTextContent(/does not match an active sign-in/);
    expect(window.location.hash).toBe("");
    expect(exchangeCalled).not.toHaveBeenCalled();
    expect(getSessionToken()).toBeNull();
  });

  it("sends a signed-out /cli/authorize visit through sign-in, and back", async () => {
    const { findByText } = renderAt(`/cli/authorize?id=${CLI_ATTEMPT}`, false);
    expect(await findByText("Sign in with GitHub")).toBeInTheDocument();
    // Approving a terminal belongs to an account, so the attempt id rides
    // the returnTo the shell builds, and sign-in lands back on the ask.
    // The one call the sign-in page makes is the public config read.
    expect(vi.mocked(fetch).mock.calls.map(([input]) => String(input))).toEqual(
      [expect.stringContaining("/v1/config")],
    );
    expect(consumePostLoginPath()).toBe(`/cli/authorize?id=${CLI_ATTEMPT}`);
  });

  it("asks on /cli/authorize, and approving posts the decision", async () => {
    route(
      (path, method) =>
        method === "POST" && path === `/v1/cli-sessions/${CLI_ATTEMPT}/approve`,
      () => new Response(null, { status: 204 }),
    );
    const { findByRole, getByRole, findByText } = renderAt(
      `/cli/authorize?id=${CLI_ATTEMPT}`,
    );
    await findByRole("heading", { level: 1, name: "Sign in the flyco CLI?" });

    fireEvent.click(getByRole("button", { name: "Approve sign-in" }));

    expect(await findByText(/Signed in/)).toBeInTheDocument();
    expect(
      vi.mocked(fetch).mock.calls.some(
        ([input, init]) =>
          String(input).endsWith(`/v1/cli-sessions/${CLI_ATTEMPT}/approve`) &&
          init?.method === "POST",
      ),
    ).toBe(true);
  });

  it("denies on /cli/authorize, posting the refusal", async () => {
    route(
      (path, method) =>
        method === "POST" && path === `/v1/cli-sessions/${CLI_ATTEMPT}/deny`,
      () => new Response(null, { status: 204 }),
    );
    const { findByRole, getByRole, findByText } = renderAt(
      `/cli/authorize?id=${CLI_ATTEMPT}`,
    );
    await findByRole("heading", { level: 1, name: "Sign in the flyco CLI?" });

    fireEvent.click(getByRole("button", { name: "Deny" }));

    expect(await findByText(/sign-in was refused/)).toBeInTheDocument();
    expect(
      vi.mocked(fetch).mock.calls.some(
        ([input, init]) =>
          String(input).endsWith(`/v1/cli-sessions/${CLI_ATTEMPT}/deny`) &&
          init?.method === "POST",
      ),
    ).toBe(true);
  });

  it("rejects Deny-to-Approve path injection payloads on /cli/authorize", async () => {
    const { findByRole, queryByRole } = renderAt(
      `/cli/authorize?id=${CLI_ATTEMPT}/approve%23`,
    );
    expect(await findByRole("alert")).toBeInTheDocument();
    expect(queryByRole("button", { name: "Deny" })).not.toBeInTheDocument();
    expect(
      queryByRole("button", { name: "Approve sign-in" }),
    ).not.toBeInTheDocument();
  });

  it("renders /cli/authorize without the session rail", async () => {
    const { findByRole, queryByRole } = renderAt(`/cli/authorize?id=${CLI_ATTEMPT}`);
    await findByRole("heading", { level: 1, name: "Sign in the flyco CLI?" });

    // A signed-in visitor approving a terminal is not yet inside the
    // product the rail navigates — it must not be there.
    expect(
      queryByRole("button", { name: "Open navigation" }),
    ).not.toBeInTheDocument();
    expect(queryByRole("navigation")).not.toBeInTheDocument();
  });

  it("says so on /cli/authorize when the URL names no attempt", async () => {
    const { findByRole, queryByRole } = renderAt("/cli/authorize");
    expect(await findByRole("alert")).toBeInTheDocument();
    // With nothing to name, neither answer exists to give.
    expect(
      queryByRole("button", { name: "Approve sign-in" }),
    ).not.toBeInTheDocument();
  });

  it("surfaces a refused approval rather than claiming it", async () => {
    route(
      (path, method) =>
        method === "POST" && path === `/v1/cli-sessions/${CLI_ATTEMPT}/approve`,
      () =>
        new Response(
          JSON.stringify({
            type: "https://flyco.dev/problems/cli-session-gone",
            title: "Gone",
            status: 410,
            detail: "The sign-in attempt has expired.",
          }),
          {
            status: 410,
            headers: { "content-type": "application/problem+json" },
          },
        ),
    );
    const { findByRole, getByRole, findByText } = renderAt(
      `/cli/authorize?id=${CLI_ATTEMPT}`,
    );
    await findByRole("heading", { level: 1, name: "Sign in the flyco CLI?" });

    fireEvent.click(getByRole("button", { name: "Approve sign-in" }));

    expect(await findByText("The sign-in attempt has expired.")).toBeInTheDocument();
    // The ask stays up: the refusal is a fact about the attempt, not a
    // reason to pretend the approval landed.
    expect(
      getByRole("heading", { level: 1, name: "Sign in the flyco CLI?" }),
    ).toBeInTheDocument();
  });

  it("renders / as the composer, with the session list in the rail beside it", async () => {
    const { getByLabelText, findByText } = renderAt("/");
    expect(getByLabelText("Describe a task")).toBeInTheDocument();
    // The list is the rail's, not the page's: home asks one question, and
    // repeating the list under it would be the same list one navigation
    // further from where it is used.
    expect(getByLabelText("Search sessions by title or repository")).toBeInTheDocument();
    expect(await findByText("No sessions yet.")).toBeInTheDocument();
    // Shared SessionsProvider in AppShell serves both SessionNav and Home with one fetch.
    const sessionListGets = vi
      .mocked(fetch)
      .mock.calls.filter(
        ([input, init]) =>
          new URL(String(input instanceof Request ? input.url : input)).pathname === "/v1/sessions" &&
          (init?.method ?? "GET").toUpperCase() === "GET",
      );
    expect(sessionListGets).toHaveLength(1);
  });

  it("refuses to send until every prerequisite is present", async () => {
    const { findByRole } = renderAt("/");
    // Nothing is linked in the fixture, so the button says which of the
    // three prerequisites is missing rather than failing on submit.
    expect(
      await findByRole("button", { name: "Connect an agent first" }),
    ).toBeDisabled();
  });

  it("sends a first visitor with nothing linked to the welcome flow", async () => {
    const { findByRole } = renderAt("/", true, false);
    expect(
      await findByRole("heading", { level: 1, name: "Meet flyco" }),
    ).toBeInTheDocument();
  });

  it("sends a signed-out visit to /welcome through sign-in, and back", async () => {
    const { findByText } = renderAt("/welcome", false);
    expect(await findByText("Sign in with GitHub")).toBeInTheDocument();
    // The first run belongs to an account: nothing of it was drawn, no
    // protected call went out — the sign-in page's public config read is
    // the one exception — and sign-in returns here.
    expect(vi.mocked(fetch).mock.calls.map(([input]) => String(input))).toEqual(
      [expect.stringContaining("/v1/config")],
    );
    expect(consumePostLoginPath()).toBe("/welcome");
  });

  it("paints nothing on /welcome until readiness has been read", async () => {
    vi.mocked(fetch).mockImplementation(() => new Promise(() => undefined));
    const { queryByRole } = renderAt("/welcome");
    await new Promise((resolve) => setTimeout(resolve, 50));
    // Not the first page: a flow that started now would start from
    // "nothing is linked" and never hear otherwise.
    expect(queryByRole("heading", { level: 1 })).not.toBeInTheDocument();
  });

  it("shows on /welcome what is linked already, as a refresh mid-flow finds it", async () => {
    route(
      (path, method) => method === "GET" && path === "/v1/harness-accounts",
      () =>
        new Response(
          JSON.stringify([
            {
              id: "harness-2",
              harness: "claude_code",
              label: "me@lexo.cool",
              linked_at_unix: 1_787_000_000,
              expires_at_unix: 1_787_028_800,
              models: [],
              usage: { state: "unmetered" as const },
            },
          ]),
          { status: 200, headers: { "content-type": "application/json" } },
        ),
    );
    const { findByRole, findByText, getByRole } = renderAt("/welcome");
    await findByRole("heading", { level: 1, name: "Meet flyco" });
    getByRole("button", { name: "Next" }).click();
    await findByRole("heading", { level: 1, name: "Link the agents you use" });
    expect(await findByText("Linked · me@lexo.cool")).toBeInTheDocument();
    expect(getByRole("button", { name: "Next" })).toBeEnabled();
  });

  it("renders /welcome as the first page of the linear flow", async () => {
    const { findByRole, getByRole } = renderAt("/welcome");
    expect(
      await findByRole("heading", { level: 1, name: "Meet flyco" }),
    ).toBeInTheDocument();
    expect(getByRole("button", { name: "Next" })).toBeInTheDocument();
  });

  it("lists every agent next, never asking which one, with nothing to skip", async () => {
    const { findByRole, getByRole, queryByRole } = renderAt("/welcome");
    await findByRole("heading", { level: 1, name: "Meet flyco" });
    expect(
      queryByRole("button", { name: "Skip for now" }),
    ).not.toBeInTheDocument();
    getByRole("button", { name: "Next" }).click();

    // The agent is chosen per task in the composer, so the first run only
    // links agents: one page listing them all, nothing to skip and no way
    // past it with nothing linked.
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Link the agents you use",
      }),
    ).toBeInTheDocument();
    expect(getByRole("radio", { name: /^Claude Code/ })).toBeInTheDocument();
    expect(getByRole("radio", { name: /^Codex/ })).toBeInTheDocument();
    expect(getByRole("button", { name: "Next" })).toBeDisabled();
    expect(
      queryByRole("button", { name: "Skip for now" }),
    ).not.toBeInTheDocument();
  });

  it("renders /connect/harness as stage B on its own", async () => {
    const { findByRole, getByRole } = renderAt("/connect/harness");
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Link the agents you use",
      }),
    ).toBeInTheDocument();
    // Opened from somewhere else, so Back on the first page leads back there.
    expect(getByRole("button", { name: "Back" })).toBeInTheDocument();
  });

  it("walks only the named agent's page on /connect/harness?agent=", async () => {
    const { findByRole } = renderAt("/connect/harness?agent=codex");
    expect(
      await findByRole("heading", { level: 1, name: "Link Codex" }),
    ).toBeInTheDocument();
  });

  it("renders /connect/models as the model stage on its own", async () => {
    const { findByRole, getByRole } = renderAt("/connect/models");
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Link the models you use",
      }),
    ).toBeInTheDocument();
    expect(getByRole("radio", { name: /^ChatGPT/ })).toBeInTheDocument();
    expect(getByRole("radio", { name: /^Grok/ })).toBeInTheDocument();
    expect(getByRole("button", { name: "Back" })).toBeInTheDocument();
  });

  it("walks only the named vendor's page on /connect/models?provider=", async () => {
    const { findByRole } = renderAt("/connect/models?provider=openai");
    expect(
      await findByRole("heading", { level: 1, name: "Link ChatGPT" }),
    ).toBeInTheDocument();
  });

  it("exchanges the fragment callback on /connect/return and tells the tab flyco carries on elsewhere", async () => {
    rememberProviderOauthAttempt("azure", "az_state_1", CLI_ATTEMPT);
    window.history.replaceState(
      null,
      "",
      "/connect/return#provider=azure&code=az_code_1&state=az_state_1",
    );
    route(
      (path, method) =>
        method === "POST" && path === "/v1/providers/azure/oauth/exchange",
      () =>
        json({
          state: "authorized",
          account: "me@lexo.cool",
          choices: [],
        }),
    );
    const { findByRole, getByText, queryByRole } = renderAt("/connect/return");
    expect(
      await findByRole("heading", { level: 1, name: "Signed in with Azure" }),
    ).toBeInTheDocument();
    expect(window.location.hash).toBe("");
    expect(postedTo("/v1/providers/azure/oauth/exchange")).toEqual({
      attempt_id: CLI_ATTEMPT,
      state: "az_state_1",
      code: "az_code_1",
    });
    expect(getByText(/You can close this tab/)).toBeInTheDocument();
    // Nothing to press: this tab is not where the flow is.
    expect(queryByRole("button")).not.toBeInTheDocument();
  });

  it("rejects an unmatched /connect/return callback without calling exchange", async () => {
    window.history.replaceState(
      null,
      "",
      "/connect/return#provider=codespaces&code=victim_code&state=cs_attacker",
    );
    const exchangeCalled = vi.fn();
    route(
      (path, method) =>
        method === "POST" && path === "/v1/providers/codespaces/oauth/exchange",
      () => {
        exchangeCalled();
        return json({ state: "authorized", account: "victim", choices: [] });
      },
    );
    const { findByRole, getByText } = renderAt("/connect/return");
    expect(
      await findByRole("heading", {
        level: 1,
        name: "GitHub Codespaces did not complete the sign-in",
      }),
    ).toBeInTheDocument();
    expect(window.location.hash).toBe("");
    expect(exchangeCalled).not.toHaveBeenCalled();
    expect(
      getByText(/does not match an active sign-in in this browser/),
    ).toBeInTheDocument();
  });

  it("explains a refused consent and carries one action back into the flow", async () => {
    rememberProviderOauthAttempt("gcp", "gcp_state_2", CLI_ATTEMPT);
    window.history.replaceState(
      null,
      "",
      "/connect/return#provider=gcp&error=access_denied&error_description=denied&state=gcp_state_2",
    );
    route(
      (path, method) =>
        method === "POST" && path === "/v1/providers/gcp/oauth/exchange",
      () =>
        new Response(
          JSON.stringify({
            type: "https://flyco.dev/problems/google-rejected",
            title: "Unprocessable Entity",
            status: 422,
            detail: "Google refused this sign-in: access_denied: denied",
          }),
          {
            status: 422,
            headers: { "content-type": "application/problem+json" },
          },
        ),
    );
    const { findByRole, getByText, getByRole } = renderAt("/connect/return");
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Google Cloud did not complete the sign-in",
      }),
    ).toBeInTheDocument();
    expect(getByText(/Cloud Shell needs no approval/)).toBeInTheDocument();
    expect(getByText("access_denied: denied")).toBeInTheDocument();
    // The one action: back to the compute stage to pick another road.
    fireEvent.click(getByRole("button", { name: "Try another way" }));
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Where should sessions run?",
      }),
    ).toBeInTheDocument();
  });

  it("renders /connect/compute as stage C on its own", async () => {
    const { findByRole } = renderAt("/connect/compute");
    expect(
      await findByRole("heading", {
        level: 1,
        name: "Where should sessions run?",
      }),
    ).toBeInTheDocument();
  });

  it("enrolls a machine on /connect/compute, command and all", async () => {
    const { findByRole, findByText, getByRole, getByText } =
      renderAt("/connect/compute");
    await findByRole("heading", {
      level: 1,
      name: "Where should sessions run?",
    });

    getByRole("radio", { name: /Your own machine/ }).click();
    getByRole("button", { name: "Next" }).click();

    // The command comes from the control plane, which is the only thing
    // that knows this deployment's own origin.
    expect(await findByText(command(HOST_ENROLL_COMMAND))).toBeInTheDocument();
    expect(getByRole("button", { name: "Copy" })).toBeInTheDocument();
    expect(getByText(/needs Podman/)).toBeInTheDocument();
    expect(getByRole("status")).toHaveTextContent("Waiting for the machine…");
    expect(getByRole("button", { name: "Next" })).toHaveAttribute(
      "title",
      "Run the command on the machine to continue",
    );
  });

  it("offers a model-only user compute, not a native sign-in", async () => {
    // One linked Grok subscription, nothing else: the home page's
    // readiness cards must ask for compute — the account already counts
    // as an agent credential, so there is no Connect-an-agent card.
    route(
      (path, method) => method === "GET" && path === "/v1/model-accounts",
      () =>
        json([
          {
            id: "acct-grok",
            provider: "xai",
            label: "@lexo",
            linked_at_unix: 1_787_000_000,
            expires_at_unix: 1_787_003_600,
            harnesses: ["claude_code", "pi", "may"],
            models: [
              {
                id: "grok-4.7",
                label: "Grok 4.7",
                description: "Grok 4.7",
                is_default: true,
                efforts: [],
                default_effort: null,
              },
            ],
          },
        ]),
    );

    const { findByRole, queryByRole } = renderAt("/");

    expect(await findByRole("link", { name: "Add compute" })).toBeInTheDocument();
    // The account's harnesses are offered in the composer — the chip is
    // the popover trigger, not the "Connect an agent" link.
    expect(await findByRole("button", { name: "Claude Code" })).toBeInTheDocument();
    expect(queryByRole("link", { name: "Connect an agent" })).toBeNull();
  });

  it("renders a bound session's model and account as a readout, not a control", async () => {
    // A Pi session bound to a Grok subscription: the gateway owns model
    // and mode for the session's life, so neither is an editable chip —
    // and there is no native plan quota to ring.
    route(
      (path, method) => method === "GET" && path === "/v1/model-accounts",
      () =>
        json([
          {
            id: "acct-grok",
            provider: "xai",
            label: "@lexo",
            linked_at_unix: 1_787_000_000,
            expires_at_unix: 1_787_003_600,
            harnesses: ["claude_code", "pi", "may"],
            models: [
              {
                id: "grok-4.7",
                label: "Grok 4.7",
                description: "Grok 4.7",
                is_default: true,
                efforts: [],
                default_effort: null,
              },
            ],
          },
        ]),
    );
    route(
      (path, method) => method === "GET" && path === "/v1/sessions/bound-pi",
      () =>
        json({
          id: "bound-pi",
          title: "Bound Pi session",
          repos: [
            {
              slug: "octocat/hello-world",
              branch: "main",
              dir: "hello-world",
              added_by: "user",
            },
          ],
          harness: "pi",
          model: { model: "grok-4.7" },
          model_account_id: "acct-grok",
          permission_mode: "default",
          state: "active",
          machine_origin: "auto",
          created_at_unix: 0,
          last_active_unix: 0,
          budget: { limit: 10_000_000, spent: 0, remaining: 10_000_000, stage: "ok" },
        }),
    );

    const { findByText, queryByTitle } = renderAt("/sessions/bound-pi");

    expect(await findByText("grok-4.7")).toBeInTheDocument();
    expect(await findByText("@lexo")).toBeInTheDocument();
    // Neither the mode nor the model is a control on a bound session:
    // the gateway account owns both for the session's life.
    expect(queryByTitle("Permission mode")).toBeNull();
    expect(queryByTitle("Model")).toBeNull();
  });

  it("lets a bound May session pick model and effort from its account's catalog", async () => {
    // A May session bound to an OpenAI account: unlike the other gateways
    // the model is a live control, but only ever over the bound account's
    // own catalog — the harness's wider list never leaks in.
    const session = (model: string, effort?: string) =>
      json({
        id: "bound-may",
        title: "Bound May session",
        repos: [],
        harness: "may",
        model: { model, effort: effort ?? null },
        model_account_id: "acct-codex",
        permission_mode: "default",
        state: "active",
        machine_origin: "auto",
        created_at_unix: 0,
        last_active_unix: 0,
        budget: { limit: 10_000_000, spent: 0, remaining: 10_000_000, stage: "ok" },
      });
    route(
      (path, method) => method === "GET" && path === "/v1/model-accounts",
      () =>
        json([
          {
            id: "acct-codex",
            provider: "openai",
            label: "@lexo",
            linked_at_unix: 1_787_000_000,
            expires_at_unix: 1_787_003_600,
            harnesses: ["may"],
            models: [
              {
                id: "gpt-5.6-terra",
                label: "GPT-5.6-Terra",
                description: "Balanced agentic coding model.",
                is_default: true,
                efforts: ["low", "medium", "high", "xhigh", "max", "ultra"],
                default_effort: "medium",
              },
              {
                id: "gpt-5.6-luna",
                label: "GPT-5.6-Luna",
                description: "Fast companion model.",
                is_default: false,
                efforts: ["low", "medium", "high", "xhigh", "max"],
                default_effort: "medium",
              },
            ],
          },
        ]),
    );
    route(
      (path, method) => method === "GET" && path === "/v1/sessions/bound-may",
      () => session("gpt-5.6-terra"),
    );
    route(
      (path, method) => method === "PATCH" && path === "/v1/sessions/bound-may",
      (init) => {
        const body = JSON.parse(String(init?.body)) as {
          model: { model: string; effort?: string | null };
        };
        return session(body.model.model, body.model.effort ?? undefined);
      },
    );

    const { findByRole, getByTitle, findAllByRole } =
      renderAt("/sessions/bound-may");

    // Bound or not, a May session's model is a control — its account's
    // identity stays beside it in the same place a readout would be.
    const chip = await findByRole("button", { name: /GPT-5.6-Terra/ });
    expect(getByTitle("Model")).toBeInTheDocument();
    chip.click();
    (await findByRole("button", { name: "Choose a model" })).click();

    // Exactly the bound catalog: both its models, and nothing foreign.
    const options = await findAllByRole("option");
    expect(options.map((option) => option.textContent)).toEqual([
      expect.stringContaining("GPT-5.6-Terra"),
      expect.stringContaining("GPT-5.6-Luna"),
    ]);

    (await findByRole("option", { name: /GPT-5.6-Luna/ })).click();
    const patches = () =>
      vi
        .mocked(fetch)
        .mock.calls.filter(
          ([input, init]) =>
            String(input instanceof Request ? input.url : input).endsWith(
              "/v1/sessions/bound-may",
            ) && init?.method === "PATCH",
        )
        .map(([, init]) => JSON.parse(String(init?.body)));
    // The model pick alone is a PATCH — Luna opens on her own default.
    await vi.waitFor(() => {
      expect(patches().at(-1)).toEqual({
        model: { model: "gpt-5.6-luna", effort: "medium" },
      });
    });

    // The pick's PATCH must have committed — a move while `saving`
    // holds is dropped on purpose.
    await findByRole("button", { name: /GPT-5.6-Luna/ });
    // Luna's rail, up to her own top rung — the effort rides the same
    // PATCH the model did.
    const slider = await findByRole("slider", { name: "Effort" });
    fireEvent.keyDown(slider, { key: "End" });
    await vi.waitFor(() => {
      expect(patches().at(-1)).toEqual({
        model: { model: "gpt-5.6-luna", effort: "max" },
      });
    });
  });

  it("a may_work_changed frame refreshes only the open May panel", async () => {
    // A bound May session with a live machine — the work panel's own
    // reads go through `POST /v1/sessions/:id/may`.
    const session = () =>
      json({
        id: "bound-may",
        title: "Bound May session",
        repos: [],
        harness: "may",
        model: { model: "gpt-5.6-terra", effort: null },
        model_account_id: "acct-codex",
        permission_mode: "default",
        state: "active",
        machine_origin: "auto",
        created_at_unix: 0,
        last_active_unix: 0,
        budget: { limit: 10_000_000, spent: 0, remaining: 10_000_000, stage: "ok" },
      });
    route(
      (path, method) => method === "GET" && path === "/v1/sessions/bound-may",
      () => session(),
    );
    const posts = vi.mocked(fetch).mock.calls;
    const backgroundPosts = () =>
      posts.filter(([input, init]) => {
        const url = String(input instanceof Request ? input.url : input);
        if (!url.endsWith("/v1/sessions/bound-may/may") || init?.method !== "POST") {
          return false;
        }
        return (JSON.parse(String(init.body)) as { action: string }).action === "background";
      }).length;
    route(
      (path, method) => method === "POST" && path === "/v1/sessions/bound-may/may",
      () =>
        json({
          kind: "background",
          work: { jobs: [], subagents: [], pipelines: [] },
        }),
    );

    // The user stream stood up as an enqueueable SSE body.
    const base = vi.mocked(fetch).getMockImplementation();
    const encoder = new TextEncoder();
    const feeds: ReadableStreamDefaultController<Uint8Array>[] = [];
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/events") {
        return Promise.resolve(
          new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                feeds.push(controller);
              },
            }),
            { status: 200, headers: { "content-type": "text/event-stream" } },
          ),
        );
      }
      if (url.pathname === "/v1/sessions/bound-may/machine") {
        return Promise.resolve(
          json({
            machine_id: "machine-1",
            type: "m7g.xlarge",
            state: "running",
            hourly: 163_200,
            spec: { machine_type: "m7g.xlarge", cores: 4, memory_gb: 32, spot: false },
          }),
        );
      }
      return base!(input, init);
    });

    const { findByRole } = renderAt("/sessions/bound-may");
    const chip = await findByRole("button", { name: "May" });
    chip.click();
    (await findByRole("button", { name: "Jobs" })).click();
    await vi.waitFor(() => expect(backgroundPosts()).toBe(1));
    await vi.waitFor(() => expect(feeds.length).toBeGreaterThan(0));

    let seq = 0;
    const push = (section: string) => {
      seq += 1;
      const frame = `id: ${seq}\ndata: ${JSON.stringify({
        session: "bound-may",
        seq,
        event: {
          type: "harness",
          event: { type: "may_work_changed", section },
        },
      })}\n\n`;
      for (const feed of feeds) {
        feed.enqueue(encoder.encode(frame));
      }
    };

    // An unrelated section is not the open panel's.
    push("tasks");
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(backgroundPosts()).toBe(1);

    // Two consecutive invalidations of the same section each refresh.
    push("background");
    await vi.waitFor(() => expect(backgroundPosts()).toBe(2));
    push("background");
    await vi.waitFor(() => expect(backgroundPosts()).toBe(3));

    // A closed panel never refreshes.
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
    fireEvent.keyDown(document.body, { key: "Escape" });
    push("background");
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(backgroundPosts()).toBe(3);

    // Reopened, the panel reads again — and the next event moves too.
    chip.click();
    (await findByRole("button", { name: "Jobs" })).click();
    await vi.waitFor(() => expect(backgroundPosts()).toBe(4));
    push("background");
    await vi.waitFor(() => expect(backgroundPosts()).toBe(5));
  });

  it("a may_questions_changed frame refreshes only the open questions form", async () => {
    const session = () =>
      json({
        id: "bound-may",
        title: "Bound May session",
        repos: [],
        harness: "may",
        model: { model: "gpt-5.6-terra", effort: null },
        model_account_id: "acct-codex",
        permission_mode: "default",
        state: "active",
        machine_origin: "auto",
        created_at_unix: 0,
        last_active_unix: 0,
        budget: { limit: 10_000_000, spent: 0, remaining: 10_000_000, stage: "ok" },
      });
    route(
      (path, method) => method === "GET" && path === "/v1/sessions/bound-may",
      () => session(),
    );
    const posts = vi.mocked(fetch).mock.calls;
    const questionPosts = () =>
      posts.filter(([input, init]) => {
        const url = String(input instanceof Request ? input.url : input);
        if (!url.endsWith("/v1/sessions/bound-may/may") || init?.method !== "POST") {
          return false;
        }
        return (JSON.parse(String(init.body)) as { action: string }).action === "questions";
      }).length;
    route(
      (path, method) => method === "POST" && path === "/v1/sessions/bound-may/may",
      () =>
        json({
          kind: "questions",
          requests: [],
        }),
    );

    const base = vi.mocked(fetch).getMockImplementation();
    const encoder = new TextEncoder();
    const feeds: ReadableStreamDefaultController<Uint8Array>[] = [];
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/events") {
        return Promise.resolve(
          new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                feeds.push(controller);
              },
            }),
            { status: 200, headers: { "content-type": "text/event-stream" } },
          ),
        );
      }
      if (url.pathname === "/v1/sessions/bound-may/machine") {
        return Promise.resolve(
          json({
            machine_id: "machine-1",
            type: "m7g.xlarge",
            state: "running",
            hourly: 163_200,
            spec: { machine_type: "m7g.xlarge", cores: 4, memory_gb: 32, spot: false },
          }),
        );
      }
      return base!(input, init);
    });

    const { findByRole } = renderAt("/sessions/bound-may");
    const chip = await findByRole("button", { name: "May" });
    chip.click();
    (await findByRole("button", { name: /Questions/ })).click();
    await vi.waitFor(() => expect(questionPosts()).toBe(1));
    await vi.waitFor(() => expect(feeds.length).toBeGreaterThan(0));

    let seq = 0;
    const push = (pending: number) => {
      seq += 1;
      const frame = `id: ${seq}\ndata: ${JSON.stringify({
        session: "bound-may",
        seq,
        event: {
          type: "harness",
          event: { type: "may_questions_changed", pending },
        },
      })}\n\n`;
      for (const feed of feeds) {
        feed.enqueue(encoder.encode(frame));
      }
    };

    // Two consecutive events each re-read the open form, and the badge
    // shows the latest count.
    push(2);
    await vi.waitFor(() => expect(questionPosts()).toBe(2));
    push(1);
    await vi.waitFor(() => expect(questionPosts()).toBe(3));

    // A closed panel never refreshes.
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });
    fireEvent.keyDown(document.body, { key: "Escape" });
    push(0);
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(questionPosts()).toBe(3);

    // Reopened, the form reads again — and the next event moves too.
    chip.click();
    (await findByRole("button", { name: /Questions/ })).click();
    await vi.waitFor(() => expect(questionPosts()).toBe(4));
    push(3);
    await vi.waitFor(() => expect(questionPosts()).toBe(5));
  });

  it("renders /sessions/:id as a header, a transcript and a composer", async () => {
    const { findByRole, findByText, getByLabelText } = renderAt("/sessions/abc-123");

    // The title, not the id: a session is identified by what it is for.
    expect(
      await findByRole("button", { name: "Audit the relay for dropped frames" }),
    ).toBeInTheDocument();
    expect(getByLabelText("Message the agent")).toBeInTheDocument();
    // The prompt already went out with `POST /v1/sessions` and the machine
    // is being built, so the empty transcript is the build itself — and
    // the one sentence a new user needs, which is that nothing is being
    // asked of them.
    expect(
      await findByText(
        "Your task is queued and will start as soon as the machine is ready.",
      ),
    ).toBeInTheDocument();
    expect(getByLabelText("Provisioning")).toBeInTheDocument();
    expect(await findByText("Reserving a machine on AWS")).toBeInTheDocument();
  });

  it("holds the timeline's place over a prompt the queue has not answered yet", async () => {
    // The prompt reaches the room before the queue reaches the job, so
    // the first thing a new session's transcript holds is the user's own
    // message and nothing about the machine. The build is still the story
    // of that page, and it must not go blank between the two.
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (!/^\/v1\/sessions\/[^/]+\/events$/.test(url.pathname)) {
        return base!(input, init);
      }
      return new Response(
        JSON.stringify({
          events: [
            {
              seq: 1,
              at_unix: 1_800_000_000,
              event: { type: "user_message", text: "Audit the relay for dropped frames" },
            },
          ],
          more: false,
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    });
    const { findByText, findByLabelText, queryByText } = renderAt("/sessions/abc-123");

    expect(await findByLabelText("Provisioning")).toBeInTheDocument();
    expect(await findByText("Reserving a machine on AWS")).toBeInTheDocument();
    expect(
      queryByText("Your task is queued and will start as soon as the machine is ready."),
    ).not.toBeInTheDocument();
  });

  it("asks a running session with no events for a message", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const response = await base!(input, init);
      if (!/^\/v1\/sessions\/[^/]+$/.test(url.pathname)) {
        return response;
      }
      // The same session, but with a machine that is up and an agent that
      // has nothing to do until someone speaks.
      const session = (await response.json()) as Record<string, unknown>;
      return new Response(
        JSON.stringify({ ...session, state: "active", activity: "idle" }),
        {
          status: 200,
          headers: { "content-type": "application/json" },
        },
      );
    });
    const { findByText, queryByLabelText } = renderAt("/sessions/abc-123");

    expect(
      await findByText(
        "Nothing has happened yet. Send a message to get the agent started.",
      ),
    ).toBeInTheDocument();
    expect(queryByLabelText("Provisioning")).not.toBeInTheDocument();
  });

  it("renders a session that does not exist as a problem with a way back", async () => {
    // A 404 on the session is definitive: the relay stops instead of
    // backing off forever behind a `Reconnecting…` pill that will never
    // become anything (issue #137).
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (!url.pathname.startsWith("/v1/sessions/abc-123")) {
        return base!(input, init);
      }
      return new Response(
        JSON.stringify({
          type: "https://flyco.dev/problems/not-found",
          title: "Not Found",
          status: 404,
          detail: "no session with that id",
        }),
        {
          status: 404,
          headers: { "content-type": "application/problem+json" },
        },
      );
    });
    const { findByRole, getByRole, queryByText } =
      renderAt("/sessions/abc-123");

    const notice = await findByRole("alert");
    expect(notice).toHaveTextContent("no session with that id");
    expect(
      getByRole("button", { name: "Back to sessions" }),
    ).toBeInTheDocument();
    expect(queryByText("Reconnecting…")).not.toBeInTheDocument();
    expect(queryByText("Loading")).not.toBeInTheDocument();
  });

  it("re-reads the machine when the room says the session moved onto another one", async () => {
    // The header quotes a rate, and a rate for the machine the session used
    // to be on is a bill nobody is being sent (issue #135). The stream says
    // the session moved; the page asks the control plane what it moved to.
    //
    // The user stream is a module singleton shared across the whole file,
    // so it is driven by standing the `GET /v1/events` fetch up as an
    // enqueueable SSE body rather than by stubbing a socket class.
    const base = vi.mocked(fetch).getMockImplementation();
    const encoder = new TextEncoder();
    const feeds: ReadableStreamDefaultController<Uint8Array>[] = [];
    let reads = 0;
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/events") {
        return Promise.resolve(
          new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                feeds.push(controller);
              },
            }),
            { status: 200, headers: { "content-type": "text/event-stream" } },
          ),
        );
      }
      if (!/^\/v1\/sessions\/[^/]+\/machine$/.test(url.pathname)) {
        return base!(input, init);
      }
      reads += 1;
      const response = await base!(input, init);
      const machine = (await response.json()) as Record<string, unknown>;
      // The first read is the machine the session started on; every read
      // after the move answers with the one it moved to.
      return new Response(
        JSON.stringify(
          reads === 1
            ? machine
            : {
                ...machine,
                hourly: 163_200,
                spec: {
                  ...(machine["spec"] as object),
                  machine_type: "m7g.xlarge",
                },
              },
        ),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    });

    const { findByText } = renderAt("/sessions/abc-123");
    expect(await findByText("t3.large")).toBeInTheDocument();

    await vi.waitFor(() => expect(feeds.length).toBeGreaterThan(0));
    const frame = `id: 1\ndata: ${JSON.stringify({
      session: "abc-123",
      seq: null,
      event: {
        type: "machine_changed",
        machine_type: "m7g.xlarge",
        hourly: 163_200,
        spot: true,
        restarted: true,
      },
    })}\n\n`;
    for (const feed of feeds) {
      feed.enqueue(encoder.encode(frame));
    }

    expect(
      await findByText("m7g.xlarge"),
    ).toBeInTheDocument();
  });

  it("replaces the composer with a pending approval prompt instead of rendering an approval card in the transcript", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    const encoder = new TextEncoder();
    const feeds: ReadableStreamDefaultController<Uint8Array>[] = [];
    let decided: { path: string; body: unknown } | null = null;
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (url.pathname === "/v1/events") {
        return Promise.resolve(
          new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                feeds.push(controller);
              },
            }),
            { status: 200, headers: { "content-type": "text/event-stream" } },
          ),
        );
      }
      if (method === "POST" && url.pathname === "/v1/approvals/ap-1/decision") {
        decided = { path: url.pathname, body: JSON.parse(String(init?.body)) };
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return base!(input, init);
    });

    const { findByRole, getByRole, queryByLabelText, queryByRole } =
      renderAt("/sessions/abc-123");

    // Composer is visible before any approval is pending.
    expect(await findByRole("textbox", { name: "Message the agent" })).toBeInTheDocument();

    await vi.waitFor(() => expect(feeds.length).toBeGreaterThan(0));
    const pendingFrame = `id: 1\ndata: ${JSON.stringify({
      session: "abc-123",
      seq: 1,
      at_unix: 1_800_000_000,
      event: {
        type: "approval_pending",
        id: "ap-1",
        payload: {
          kind: "tool_use",
          tool: "Bash",
          input: { command: "uname -s -m" },
        },
      },
    })}\n\n`;
    for (const feed of feeds) {
      feed.enqueue(encoder.encode(pendingFrame));
    }

    const approvalRegion = await findByRole("region", { name: "Approval" });
    expect(approvalRegion.textContent).toContain("Run Bash");
    expect(approvalRegion.textContent).toContain("uname -s -m");
    // The approval replaces the composer slot rather than appearing beside it
    // or inside the transcript list.
    expect(queryByLabelText("Message the agent")).not.toBeInTheDocument();
    expect(queryByRole("list", { name: "Transcript" })?.contains(approvalRegion)).toBeFalsy();

    fireEvent.click(getByRole("button", { name: "Approve" }));
    await vi.waitFor(() =>
      expect(decided).toEqual({
        path: "/v1/approvals/ap-1/decision",
        body: { decision: "approved" },
      }),
    );

    const decidedFrame = `id: 2\ndata: ${JSON.stringify({
      session: "abc-123",
      seq: 2,
      at_unix: 1_800_000_005,
      event: {
        type: "approval_decided",
        id: "ap-1",
        decision: "approved",
      },
    })}\n\n`;
    for (const feed of feeds) {
      feed.enqueue(encoder.encode(decidedFrame));
    }

    // Once decided, the composer returns and no approval card stays in the transcript.
    expect(await findByRole("textbox", { name: "Message the agent" })).toBeInTheDocument();
    expect(queryByRole("region", { name: "Approval" })).not.toBeInTheDocument();
  });

  it("offers a failed session a resume, and takes it back to provisioning", async () => {
    // The page used to state the provider's error and offer nothing: no
    // way on, and a composer that refused without saying why (issue #133).
    const base = vi.mocked(fetch).getMockImplementation();
    let resumed = false;
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (
        method === "POST" &&
        /^\/v1\/sessions\/[^/]+\/resume$/.test(url.pathname)
      ) {
        resumed = true;
        const response = await base!(
          new URL(url.href.replace("/resume", "")).href,
          {},
        );
        return response;
      }
      if (method !== "GET" || !/^\/v1\/sessions\/[^/]+$/.test(url.pathname)) {
        return base!(input, init);
      }
      const response = await base!(input, init);
      const session = (await response.json()) as Record<string, unknown>;
      return new Response(
        JSON.stringify(
          resumed
            ? session
            : {
                ...session,
                state: "failed",
                activity: "idle",
                failure:
                  "AWS refused the reservation: InsufficientInstanceCapacity.",
              },
        ),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    });

    const { findByRole, findByText, getByRole, queryByLabelText } =
      renderAt("/sessions/abc-123");

    const state = await findByRole("region", { name: "Session state" });
    expect(state.textContent).toContain("Failed");
    expect(state.textContent).toContain("AWS refused the reservation");
    // And it stands where the composer would be, rather than above a box
    // that would refuse every message typed into it (issue #133).
    expect(queryByLabelText("Message the agent")).not.toBeInTheDocument();

    getByRole("button", { name: "Resume" }).click();

    // The answer is the session provisioning again, so the page comes back
    // as the build it now is rather than as the dead end it was.
    expect(
      await findByText(
        "Your task is queued and will start as soon as the machine is ready.",
      ),
    ).toBeInTheDocument();
    expect(resumed).toBe(true);
  });

  it("carries the budget raise on the paused session's own notice", async () => {
    // One notice per state, and a paused session's way out is the picker
    // rather than a second block beside it (#133, #134).
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (
        (init?.method ?? "GET").toUpperCase() !== "GET" ||
        !/^\/v1\/sessions\/[^/]+$/.test(url.pathname)
      ) {
        return base!(input, init);
      }
      const response = await base!(input, init);
      const session = (await response.json()) as Record<string, unknown>;
      return new Response(
        JSON.stringify({
          ...session,
          state: "paused",
          activity: "idle",
          budget: {
            limit: 10_000_000,
            spent: 10_000_000,
            remaining: 0,
            stage: "exhausted",
          },
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    });

    const { findByRole, getByRole, queryByLabelText } = renderAt("/sessions/abc-123");

    const state = await findByRole("region", { name: "Session state" });
    expect(state.textContent).toContain("Paused · budget exhausted");
    expect(state.textContent).toContain(
      "The $10.00 budget is spent. Raise it to continue.",
    );

    // The action is the picker itself, and its floor is the first whole
    // dollar above the spend.
    getByRole("button", { name: "Raise budget" }).click();
    expect(
      (
        getByRole("slider", {
          name: "Session budget in dollars",
        }) as HTMLInputElement
      ).min,
    ).toBe("11");
    // The notice is the whole slot: a paused session has nowhere to type
    // until the budget is raised, and a box that says so is a box that
    // should not be there.
    expect(queryByLabelText("Message the agent")).not.toBeInTheDocument();
  });

  it("covers a suspended session's composer with the notice that resumes it", async () => {
    // The machine is off, and the one thing to do about it is on the
    // notice. The box stays on the page — it is where typing resumes —
    // but it is inert under the notice until the machine is back.
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (method !== "GET") {
        return base!(input, init);
      }
      if (/^\/v1\/sessions\/[^/]+$/.test(url.pathname)) {
        const response = await base!(input, init);
        const session = (await response.json()) as Record<string, unknown>;
        return new Response(
          JSON.stringify({
            ...session,
            state: "interrupted",
            activity: "idle",
            interrupted_reason: "suspended",
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (/^\/v1\/sessions\/[^/]+\/machine$/.test(url.pathname)) {
        const response = await base!(input, init);
        const machine = (await response.json()) as Record<string, unknown>;
        return new Response(JSON.stringify({ ...machine, state: "deallocated" }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return base!(input, init);
    });

    const { findByRole, getByLabelText, getByRole } = renderAt("/sessions/abc-123");

    const state = await findByRole("region", { name: "Session state" });
    expect(state.textContent).toContain("Interrupted · suspended");
    expect(state.textContent).toContain("Its disk is kept");
    expect(getByRole("button", { name: "Resume" })).toBeInTheDocument();

    const field = getByLabelText("Message the agent");
    expect(field.closest("[inert]")).not.toBeNull();
    // Stacked above the composer in document flow, never overlaying it.
    expect(state.compareDocumentPosition(field) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("refuses a shell command while the suspended session's machine is off", async () => {
    // A `!` is delivered or nothing — it cannot be held the way a prompt
    // is, so the composer says so rather than sending it to die (§9.9).
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (method !== "GET") {
        return base!(input, init);
      }
      if (/^\/v1\/sessions\/[^/]+$/.test(url.pathname)) {
        const response = await base!(input, init);
        const session = (await response.json()) as Record<string, unknown>;
        return new Response(
          JSON.stringify({
            ...session,
            state: "interrupted",
            activity: "idle",
            interrupted_reason: "suspended",
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (/^\/v1\/sessions\/[^/]+\/machine$/.test(url.pathname)) {
        const response = await base!(input, init);
        const machine = (await response.json()) as Record<string, unknown>;
        return new Response(JSON.stringify({ ...machine, state: "deallocated" }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return base!(input, init);
    });

    const { findByRole, findByText, getByLabelText } = renderAt("/sessions/abc-123");
    await findByRole("region", { name: "Session state" });

    const field = getByLabelText("Message the agent") as HTMLTextAreaElement;
    type(field, "!cargo test");
    expect(
      await findByText("The machine is not connected — there is no bash to run it."),
    ).toBeInTheDocument();
  });

  it("keeps the session's side panels behind the collapsed drawer", async () => {
    const { findByRole, queryByLabelText, getByLabelText } =
      renderAt("/sessions/abc-123");
    await findByRole("button", { name: "Audit the relay for dropped frames" });

    // docs/ux.md §9.4: the drawer starts closed, so the transcript gets
    // the width and the terminal is one click away rather than always on.
    expect(queryByLabelText("Session panels")).not.toBeInTheDocument();
    getByLabelText("Show the panel").click();
    expect(getByLabelText("Session panels")).toBeInTheDocument();
  });

  it("asks before unlinking the account every session's agent runs on", async () => {
    // `Unlink` used to fire `DELETE /v1/harness-accounts/{id}` on the first
    // click, with nothing said about what it costs (issue #139).
    const base = vi.mocked(fetch).getMockImplementation();
    const deletes: string[] = [];
    /** What the control plane answers the unlink with, per the test's turn. */
    let refuse = false;
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (
        method === "DELETE" &&
        url.pathname.startsWith("/v1/harness-accounts/")
      ) {
        deletes.push(url.pathname);
        if (refuse) {
          return new Response(
            JSON.stringify({
              type: "https://flyco.dev/problems/harness-account-in-use",
              title: "Conflict",
              status: 409,
              detail:
                "2 session(s) still run on this account; archive them before unlinking",
              active_sessions: 2,
            }),
            {
              status: 409,
              headers: { "content-type": "application/problem+json" },
            },
          );
        }
        return new Response(null, { status: 204 });
      }
      if (method === "GET" && url.pathname === "/v1/harness-accounts") {
        return new Response(
          JSON.stringify([
            {
              id: "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d",
              harness: "claude_code",
              label: "lexo@lexo.cool",
              linked_at_unix: 1_787_000_000,
              expires_at_unix: null,
              models: [],
              usage: { state: "unmetered" as const },
            },
          ]),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      return base!(input, init);
    });

    const { findByRole, findByText, getByRole, queryByRole } =
      renderAt("/settings/agents");

    (await findByRole("button", { name: "Unlink" })).click();
    const dialog = await findByRole("alertdialog");
    expect(dialog).toHaveTextContent("Unlink lexo@lexo.cool?");
    expect(dialog).toHaveTextContent("Signing in again links it back");
    expect(deletes).toEqual([]);

    getByRole("button", { name: "Keep it" }).click();
    expect(deletes).toEqual([]);

    // And when the control plane refuses because sessions still run on the
    // harness (issue #152), the dialog says how many and points at them
    // rather than offering the button again — there is no forcing this one.
    refuse = true;
    (await findByRole("button", { name: "Unlink" })).click();
    getByRole("button", { name: "Unlink" }).click();

    expect(
      await findByText(/2 sessions are still running there/),
    ).toBeInTheDocument();
    expect(queryByRole("button", { name: "Unlink" })).toBeNull();
    expect(getByRole("link", { name: "Go to Sessions" })).toHaveAttribute(
      "href",
      "/",
    );
  });

  it("renders /settings, redirecting to Agents", async () => {
    const { findByRole } = renderAt("/settings");
    expect(
      await findByRole("heading", { level: 2, name: "Agents" }),
    ).toBeInTheDocument();
  });

  it("offers all five sections in the settings navigation", async () => {
    const { findByRole, getByRole } = renderAt("/settings/agents");
    await findByRole("heading", { level: 2, name: "Agents" });
    for (const label of [
      "Agents",
      "Compute",
      "Tools",
      "Instructions",
      "Account",
    ]) {
      expect(getByRole("link", { name: label })).toBeInTheDocument();
    }
  });

  it("renders /settings/agents with a card for each harness", async () => {
    const { findByRole, getAllByText } = renderAt("/settings/agents");
    expect(
      await findByRole("heading", { level: 2, name: "Agents" }),
    ).toBeInTheDocument();
    expect(getAllByText("Claude Code").length).toBeGreaterThan(0);
    expect(getAllByText("Codex").length).toBeGreaterThan(0);
    expect(getAllByText("Antigravity").length).toBeGreaterThan(0);
    expect(getAllByText("Not linked")).toHaveLength(4);
  });

  it("renders /settings/compute as an empty state with its one action", async () => {
    const { findByRole, getByRole } = renderAt("/settings/compute");
    expect(
      await findByRole("heading", { level: 2, name: "Compute" }),
    ).toBeInTheDocument();
    expect(getByRole("link", { name: "Add compute" })).toBeInTheDocument();
  });

  it("lists a machine the user owns beside the cloud accounts", async () => {
    // A host is a provider account like any other, so it is one more card in
    // the same run rather than a section of its own — and the facts on it
    // come from `GET /v1/hosts`, which is where a host's state lives.
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/hosts") {
        return Promise.resolve(
          new Response(
            JSON.stringify([
              {
                id: "8d1a6f30-4b7c-4e21-b0f5-9c2d6a7e4b11",
                label: "mercury",
                state: "online",
                facts: {
                  architecture: "x86_64",
                  vcpus: 16,
                  memory_mib: 65_536,
                  disk_free_gib: 812,
                  podman_version: "5.4.0",
                  kernel: "6.8.0-45-generic",
                  hostname: "mercury",
                },
                last_seen_unix: 1_790_000_600,
                created_at_unix: 1_789_991_000,
              },
            ]),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
        );
      }
      if (url.pathname === "/v1/providers") {
        return Promise.resolve(
          new Response(
            JSON.stringify([
              {
                id: "5a2c8e11-9b3d-4f60-8a71-2c4e6d8b0f39",
                kind: "host",
                label: "mercury",
                linked_at_unix: 1_789_991_000,
                // The account *is* the machine above, which is how the page
                // knows this row is already on screen as a host card rather
                // than owed a cloud one.
                host_id: "8d1a6f30-4b7c-4e21-b0f5-9c2d6a7e4b11",
              },
            ]),
            { status: 200, headers: { "content-type": "application/json" } },
          ),
        );
      }
      return base?.(input, init) ?? Promise.reject(new Error("no fixture"));
    });

    const { findByText, getByText, getByRole } = renderAt("/settings/compute");

    expect(await findByText("mercury")).toBeInTheDocument();
    expect(getByText("Online")).toBeInTheDocument();
    expect(getByText("your hardware")).toBeInTheDocument();
    expect(getByRole("button", { name: "Rename" })).toBeInTheDocument();
    expect(getByRole("button", { name: "Remove" })).toBeInTheDocument();
  });

  it("renders /settings/tools with the skill drop zone", async () => {
    const { findByRole, getByRole, queryByRole } = renderAt("/settings/tools");
    expect(
      await findByRole("heading", { level: 2, name: "Tools" }),
    ).toBeInTheDocument();
    expect(getByRole("button", { name: "Choose a file" })).toBeInTheDocument();
    // A skill belongs to the user, so the page asks nothing about which
    // agent gets it.
    expect(
      queryByRole("group", { name: "Which harness gets the skill" }),
    ).not.toBeInTheDocument();
  });

  it("renders /settings/tools/mcp-catalog with the registry's servers", async () => {
    const { findByRole, getByRole } = renderAt("/settings/tools/mcp-catalog");
    expect(
      await findByRole("heading", { level: 2, name: "Add an MCP server" }),
    ).toBeInTheDocument();
    expect(getByRole("searchbox", { name: "Search the registry" })).toBeInTheDocument();
    expect(await findByRole("button", { name: /DeepWiki/ })).toBeInTheDocument();
    // One way back, above the title, and no primary until a server is chosen.
    expect(getByRole("link", { name: "Back to Tools" })).toHaveAttribute("href", "/settings/tools");
  });

  it("renders /settings/tools/skill-catalog with the marketplace's skills", async () => {
    const { findByRole, getByRole } = renderAt("/settings/tools/skill-catalog");
    expect(await findByRole("heading", { level: 2, name: "Add a skill" })).toBeInTheDocument();
    expect(getByRole("searchbox", { name: "Search skills" })).toBeInTheDocument();
    expect(await findByRole("button", { name: /xlsx/ })).toBeInTheDocument();
    // The marketplace it came from is listed, and the built-in one cannot be
    // removed, so the row carries no Remove button.
    expect(await findByRole("list", { name: "Marketplaces" })).toBeInTheDocument();
    expect(getByRole("link", { name: "Back to Tools" })).toHaveAttribute("href", "/settings/tools");
  });

  it("installs a catalog skill on one click, posting no scope", async () => {
    let posted: unknown;
    const base = vi.mocked(fetch).getMockImplementation();
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      const method = (init?.method ?? "GET").toUpperCase();
      if (method === "POST" && url.pathname === "/v1/catalog/skills") {
        posted = JSON.parse(String(init?.body));
      }
      return base?.(input, init) ?? Promise.reject(new Error("no fixture"));
    });

    const { findByRole } = renderAt("/settings/tools/skill-catalog");
    fireEvent.click(await findByRole("button", { name: /xlsx/ }));

    // The click is the whole install — one POST naming the skill, with no
    // harness to choose, and the picker leaves for the Tools page.
    expect(await findByRole("heading", { level: 2, name: "Tools" })).toBeInTheDocument();
    expect(posted).toEqual({
      marketplace: "anthropics/skills",
      plugin: "document-skills",
      name: "xlsx",
    });
  });

  it("renders /settings/instructions with the AGENTS.md editor", async () => {
    const { findByRole, findByLabelText } = renderAt("/settings/instructions");
    expect(
      await findByRole("heading", { level: 2, name: "Instructions" }),
    ).toBeInTheDocument();
    // Labelled "AGENTS.md", not "Content": the box's own shape is not a
    // name, and the group heading already said what document this is.
    expect(await findByLabelText("AGENTS.md")).toBeInTheDocument();
  });

  it("renders /settings/account as the identity and the way out", async () => {
    const { findByRole, getByRole } = renderAt("/settings/account");
    expect(
      await findByRole("heading", { level: 2, name: "Account" }),
    ).toBeInTheDocument();
    expect(getByRole("button", { name: "Sign out" })).toBeInTheDocument();
  });

  it("renders /settings/preferences, handling an unconfigured VAPID key calmly", async () => {
    const { findByRole, findByText, getByRole } = renderAt("/settings/preferences");
    expect(
      await findByRole("heading", { level: 2, name: "Preferences" }),
    ).toBeInTheDocument();
    expect(getByRole("group", { name: "Theme" })).toBeInTheDocument();
    expect(getByRole("group", { name: "Interface size" })).toBeInTheDocument();
    expect(getByRole("group", { name: "Transcript font" })).toBeInTheDocument();
    // Push is unavailable in jsdom and the VAPID key is unconfigured; the
    // card says so instead of offering a button that cannot work.
    expect(await findByText("Unsupported here")).toBeInTheDocument();
  });

  it("renders /settings/api-keys as its own section", async () => {
    const { findByRole, getByRole } = renderAt("/settings/api-keys");
    expect(
      await findByRole("heading", { level: 2, name: "API keys" }),
    ).toBeInTheDocument();
    expect(getByRole("button", { name: /Create key/ })).toBeInTheDocument();
  });

  it("renders an unknown path as the 404 page", () => {
    const { getByText } = renderAt("/nope");
    expect(getByText("404")).toBeInTheDocument();
  });

  const boundMaySession = () =>
    json({
      id: "bound-may",
      title: "Bound May session",
      repos: [],
      harness: "may",
      model: { model: "gpt-5.6-terra", effort: null },
      model_account_id: "acct-codex",
      permission_mode: "default",
      state: "active",
      machine_origin: "auto",
      created_at_unix: 0,
      last_active_unix: 0,
      budget: { limit: 10_000_000, spent: 0, remaining: 10_000_000, stage: "ok" },
    });

  /** The bound-may route fixtures every retained-read test needs. */
  function wireBoundMay(
    answer: (init: RequestInit | undefined) => Response | Promise<Response>,
  ) {
    route(
      (path, method) => method === "GET" && path === "/v1/sessions/bound-may",
      () => boundMaySession(),
    );
    route(
      (path, method) =>
        method === "GET" && path === "/v1/sessions/bound-may/events",
      () =>
        json({
          events: [
            {
              seq: 1,
              at_unix: 0,
              event: {
                type: "user_message",
                text: "the old prompt",
                origin: "user",
              },
            },
          ],
          more: false,
        }),
    );
    const calls: (RequestInit | undefined)[] = [];
    route(
      (path, method) =>
        method === "POST" && path === "/v1/sessions/bound-may/may",
      (init) => {
        const body = JSON.parse(String(init?.body)) as { action: string };
        if (body.action !== "history") {
          return json({ kind: "refused", message: "unexpected" });
        }
        calls.push(init);
        // `route` flattens a thenable through Promise.resolve — a held
        // page is a pending promise by design.
        return answer(init) as Response;
      },
    );
    const base = vi.mocked(fetch).getMockImplementation();
    const encoder = new TextEncoder();
    const feeds: ReadableStreamDefaultController<Uint8Array>[] = [];
    vi.mocked(fetch).mockImplementation(async (input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/events") {
        return Promise.resolve(
          new Response(
            new ReadableStream<Uint8Array>({
              start(controller) {
                feeds.push(controller);
              },
            }),
            { status: 200, headers: { "content-type": "text/event-stream" } },
          ),
        );
      }
      return base!(input, init);
    });
    let seq = 10;
    const push = (event: unknown) => {
      seq += 1;
      const frame = `id: ${seq}\ndata: ${JSON.stringify({
        session: "bound-may",
        seq,
        event,
      })}\n\n`;
      for (const feed of feeds) {
        feed.enqueue(encoder.encode(frame));
      }
    };
    return { calls, feeds, push };
  }

  it("a may_rewound marker splices retained history under the live tail", async () => {
    // The read is held until the test answers it — the live turn lands
    // while the page is still out.
    const held: (() => void)[] = [];
    const { calls, push } = wireBoundMay(
      () => new Promise<Response>((resolve) => held.push(() => resolve(historyPage()))),
    );
    const historyPage = () =>
      json({
        kind: "history",
        entries: [
          { kind: "user", id: "1", text: "the old prompt", attachments: [] },
          { kind: "assistant", id: "2", text: "the old reply" },
        ],
        before: null,
        archived: false,
        revision: "r1",
      });

    const { findByText, getAllByText, queryByText } = renderAt(
      "/sessions/bound-may",
    );
    await findByText("the old prompt");

    // The marker clears the cut's rows and asks once.
    push({
      type: "harness",
      event: { type: "may_rewound", retained_prompts: 1 },
    });
    await vi.waitFor(() => expect(queryByText("the old prompt")).toBeNull());
    await vi.waitFor(() => expect(calls).toHaveLength(1));

    // A live turn lands while the read is out; an unrelated
    // invalidation never re-reads.
    push({ type: "user_message", text: "the fresh prompt", origin: "user" });
    push({
      type: "harness",
      event: { type: "may_work_changed", section: "all" },
    });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(calls).toHaveLength(1);

    // The answer splices under the live tail: the old prompt returns
    // once, its reply shows, the fresh prompt stays.
    held[0]!();
    await findByText("the old reply");
    await findByText("the fresh prompt");
    // The old prompt's rows exist exactly once — the splice restored
    // them, the live tail never echoed them.
    expect(getAllByText("the old prompt")).toHaveLength(1);
  });

  it("an unmounted route's pending retained read never asks again", async () => {
    const held: (() => void)[] = [];
    const { calls, push } = wireBoundMay(
      () =>
        new Promise<Response>((resolve) =>
          held.push(() =>
            resolve(
              json({
                kind: "history",
                entries: [
                  { kind: "user", id: "1", text: "the old prompt", attachments: [] },
                ],
                before: "5",
                archived: false,
                revision: "r1",
              }),
            ),
          ),
        ),
    );

    const { findByText, unmount } = renderAt("/sessions/bound-may");
    await findByText("the old prompt");
    push({
      type: "harness",
      event: { type: "may_rewound", retained_prompts: 1 },
    });
    await vi.waitFor(() => expect(calls).toHaveLength(1));

    // The route dies with the page still out — the answer's `before`
    // must not spend a second request.
    unmount();
    held[0]!();
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(calls).toHaveLength(1);
  });

  it("a refused retained read holds its wait — a marker inside asks nothing", async () => {
    const { calls, push } = wireBoundMay(
      () =>
        new Response(
          JSON.stringify({
            type: "https://flyco.dev/problems/request-budget-exhausted",
            title: "rate limited",
            status: 429,
          }),
          {
            status: 429,
            headers: {
              "content-type": "application/problem+json",
              "retry-after": "3600",
            },
          },
        ),
    );

    const { findByText, findByRole, findAllByText } = renderAt(
      "/sessions/bound-may",
    );
    await findByText("the old prompt");
    push({
      type: "harness",
      event: { type: "may_rewound", retained_prompts: 1 },
    });
    await vi.waitFor(() => expect(calls).toHaveLength(1));

    // A newer marker inside the wait: the state moves to the new
    // marker, but not a single extra request goes out.
    push({
      type: "harness",
      event: { type: "may_rewound", retained_prompts: 2 },
    });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(calls).toHaveLength(1);
    // The cooldown error is what's on screen — Retry stays dead.
    await findByText(/asked us to wait/);

    // The same wait gates the panel's own reads — a History click
    // inside it shows its own cooldown error and spends nothing.
    const chip = await findByRole("button", { name: "May" });
    chip.click();
    (await findByRole("button", { name: "History" })).click();
    // The banner's copy and the panel's: two wait notices, one request.
    expect(await findAllByText(/asked us to wait/)).toHaveLength(2);
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(calls).toHaveLength(1);
  });

});
