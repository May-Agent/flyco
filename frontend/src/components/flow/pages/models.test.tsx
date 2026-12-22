/**
 * The model stage against the in-memory control plane.
 *
 * What is asserted is the same contract the agent stage keeps: the list is
 * one page however many vendors there are, a sign-in exists only behind
 * its row, approval returns to the list rather than to a page saying it
 * linked, and a flow opened for one vendor finishes the moment approval
 * lands.
 */
import { describe, expect, it, vi } from "vitest";
import { fireEvent, waitFor } from "@solidjs/testing-library";
import type { ModelAccountView } from "../../../api/client";
import {
  expectEveryButtonNamed,
  json,
  primary,
  problem,
  renderFlow,
  route,
} from "../testSupport";

const ATTEMPT = "99999999-8888-4777-8666-555555555555";
const DEVICE_URL = "https://auth.openai.com/codex/device";

const ACCOUNT: ModelAccountView = {
  id: "11111111-2222-4333-8444-555555555555",
  provider: "openai",
  label: "me@lexo.cool",
  linked_at_unix: 1_787_000_000,
  expires_at_unix: 1_787_003_600,
  harnesses: ["claude_code", "codex", "pi", "may"],
  models: [
    {
      id: "gpt-5.3-codex",
      label: "GPT-5.3 Codex",
      description: "",
      is_default: true,
      efforts: [],
    },
  ],
};

function startBody() {
  return {
    attempt_id: ATTEMPT,
    user_code: "FLYC-8QK2",
    verification_url: DEVICE_URL,
    verification_url_complete: null,
    interval_seconds: 5,
    expires_at_unix: Math.floor(Date.now() / 1000) + 900,
  };
}

function isStart(path: string, method: string): boolean {
  return method === "POST" && path === "/v1/model-accounts/openai/oauth/start";
}

function isPoll(path: string, method: string): boolean {
  return method === "GET" && path === `/v1/model-accounts/oauth/${ATTEMPT}`;
}

/** The request budget's short-window refusal, with its required wait. */
function rateLimited(retryAfterSeconds: number): Response {
  return new Response(
    JSON.stringify({
      type: "https://flyco.dev/problems/rate-limited",
      title: "Too Many Requests",
      status: 429,
      detail: "retry later",
    }),
    {
      status: 429,
      headers: {
        "content-type": "application/problem+json",
        "retry-after": String(retryAfterSeconds),
      },
    },
  );
}

describe("the models list", () => {
  it("lists both subscriptions with their status, and cannot be passed with nothing linked", async () => {
    const { container, findByRole, getByRole, queryByText } = renderFlow(["model"]);

    await findByRole("heading", { level: 1, name: "Link the models you use" });
    expect(getByRole("radio", { name: /^ChatGPT/ })).toBeInTheDocument();
    expect(getByRole("radio", { name: /^Grok/ })).toBeInTheDocument();
    expect(getByRole("radio", { name: /^ChatGPT/ })).toHaveTextContent("Not linked");
    expect(queryByText(/Which model should tasks use/)).not.toBeInTheDocument();
    expect(primary(container)).toHaveTextContent("Next");
    expect(primary(container)).toBeDisabled();
    expect(primary(container)).toHaveAttribute("title", "Link at least one model to continue");
    expectEveryButtonNamed(container);
  });

  it("links the chosen vendor on its own page and comes back to the list, which now reads Linked", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      route(isStart, () => json(startBody()));
      route(isPoll, () => json({ state: "pending", interval_seconds: 5 }));
      const { container, findByRole, findByText, getByRole } = renderFlow(["model"]);
      await findByRole("heading", { level: 1, name: "Link the models you use" });

      fireEvent.click(getByRole("radio", { name: /^ChatGPT/ }));
      await waitFor(() => expect(primary(container)).toHaveTextContent("Link ChatGPT"));
      fireEvent.click(primary(container));

      await findByRole("heading", { level: 1, name: "Link ChatGPT" });
      expect(await findByText("FLYC-8QK2")).toBeInTheDocument();
      expect(getByRole("link", { name: /Open auth.openai.com\/codex\/device/ })).toHaveAttribute(
        "href",
        DEVICE_URL,
      );
      expect(primary(container)).toBeDisabled();

      route(isPoll, () => json(ACCOUNT, 201));
      await vi.advanceTimersByTimeAsync(5000);

      await findByRole("heading", { level: 1, name: "Link the models you use" });
      expect(getByRole("radio", { name: /^ChatGPT/ })).toHaveTextContent("Linked");
      expect(getByRole("radio", { name: /^ChatGPT/ })).toHaveTextContent("me@lexo.cool");
      expect(primary(container)).toBeEnabled();
    } finally {
      vi.useRealTimers();
    }
  });

  it("a refusal to start device sign-in is not mistaken for success", async () => {
    route(isStart, () =>
      problem(
        409,
        "model-oauth-device-auth-disabled",
        "Device code authorization is switched off for this ChatGPT account.",
      ),
    );
    const { container, findByRole, findByText, getByRole } = renderFlow(["model"]);
    await findByRole("heading", { level: 1, name: "Link the models you use" });

    fireEvent.click(getByRole("radio", { name: /^ChatGPT/ }));
    await waitFor(() => expect(primary(container)).toHaveTextContent("Link ChatGPT"));
    fireEvent.click(primary(container));

    await findByRole("heading", { level: 1, name: "Link ChatGPT" });
    expect(await findByText("Device sign-in is off")).toBeInTheDocument();
    expect(getByRole("link", { name: /Open ChatGPT security settings/ })).toBeInTheDocument();
    expect(primary(container)).toHaveTextContent("Try again");
  });

  it("opens xAI's prefilled approval URL when the vendor supplies one", async () => {
    route(
      (path, method) => method === "POST" && path === "/v1/model-accounts/xai/oauth/start",
      () =>
        json({
          ...startBody(),
          user_code: "XAI-8QK2",
          verification_url: "https://accounts.x.ai/oauth2/device",
          verification_url_complete: "https://accounts.x.ai/oauth2/device?user_code=XAI-8QK2",
        }),
    );
    const { findByRole, findByText, getByRole } = renderFlow(["model"], { models: ["xai"] });

    await findByRole("heading", { level: 1, name: "Link Grok" });
    expect(await findByText("XAI-8QK2")).toBeInTheDocument();
    expect(getByRole("link", { name: /Open accounts.x.ai\/oauth2\/device/ })).toHaveAttribute(
      "href",
      "https://accounts.x.ai/oauth2/device?user_code=XAI-8QK2",
    );
  });

  it("finishes a flow opened for one vendor the moment approval lands", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      route(isStart, () => json(startBody()));
      route(isPoll, () => json({ state: "pending", interval_seconds: 5 }));
      const { findByRole, findByText, onDone } = renderFlow(["model"], {
        models: ["openai"],
      });

      await findByRole("heading", { level: 1, name: "Link ChatGPT" });
      expect(await findByText("FLYC-8QK2")).toBeInTheDocument();
      route(isPoll, () => json(ACCOUNT, 201));
      await vi.advanceTimersByTimeAsync(5000);

      await waitFor(() => expect(onDone).toHaveBeenCalledOnce());
    } finally {
      vi.useRealTimers();
    }
  });

  it("waits out a short-window 429 instead of failing or polling early", async () => {
    vi.useFakeTimers();
    try {
      let polls = 0;
      route(isStart, () => json(startBody()));
      route(isPoll, () => {
        polls += 1;
        return polls === 1 ? rateLimited(30) : json({ state: "pending", interval_seconds: 5 });
      });
      const { findByText } = renderFlow(["model"], { models: ["openai"] });
      await vi.advanceTimersByTimeAsync(0);
      expect(await findByText("FLYC-8QK2")).toBeInTheDocument();

      await vi.advanceTimersByTimeAsync(4999);
      expect(polls).toBe(0);
      await vi.advanceTimersByTimeAsync(1);
      expect(polls).toBe(1);
      await vi.advanceTimersByTimeAsync(29_999);
      expect(polls).toBe(1);
      await vi.advanceTimersByTimeAsync(1);
      expect(polls).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("expires at the device deadline without asking the vendor again", async () => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-01-01T00:00:00Z"));
    try {
      let polls = 0;
      route(isStart, () =>
        json({
          ...startBody(),
          expires_at_unix: Math.floor(Date.now() / 1000) + 6,
        }),
      );
      route(isPoll, () => {
        polls += 1;
        return json({ state: "pending", interval_seconds: 5 });
      });
      const { findByText } = renderFlow(["model"], { models: ["openai"] });
      await vi.advanceTimersByTimeAsync(0);
      expect(await findByText("FLYC-8QK2")).toBeInTheDocument();

      await vi.advanceTimersByTimeAsync(5000);
      expect(polls).toBe(1);
      await vi.advanceTimersByTimeAsync(1000);

      expect(polls).toBe(1);
      expect(await findByText("Code FLYC-8QK2 expired")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("makes no further polls once the page is gone", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      let polls = 0;
      route(isStart, () => json(startBody()));
      route(isPoll, () => {
        polls += 1;
        return json({ state: "pending", interval_seconds: 5 });
      });
      const { findByText, unmount } = renderFlow(["model"], { models: ["openai"] });
      expect(await findByText("FLYC-8QK2")).toBeInTheDocument();

      unmount();
      await vi.advanceTimersByTimeAsync(15 * 60 * 1000);
      expect(polls).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });
});
