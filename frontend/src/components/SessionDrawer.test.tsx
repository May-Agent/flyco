import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "@solidjs/testing-library";

vi.mock("../api/browser", () => ({
  createBrowserFeed: vi.fn(() => ({
    state: () => "live",
    watcher: () => "w-1",
    failure: () => null,
    dispose: vi.fn(),
  })),
}));

import SessionDrawer from "./SessionDrawer";
import type { SessionRelay } from "../api/relay";

afterEach(() => {
  vi.clearAllMocks();
});

const relay: SessionRelay = {
  state: () => "live",
  failure: () => null,
  events: () => [],
  send: vi.fn(() => Promise.resolve()),
  dispose: vi.fn(),
};

const props = {
  sessionId: "s-1",
  open: true,
  onOpenChange: vi.fn(),
  relay,
  machineUp: true,
  repos: [] as never[],
  devMachine: true,
  liveRepoSummaries: new Map<string, string>(),
  computerUse: true,
  onComputerUse: vi.fn(() => Promise.resolve()),
  onError: vi.fn(),
};

describe("SessionDrawer", () => {
  it("shows the Browser tab only for a live May session", async () => {
    const may = render(() => <SessionDrawer {...props} may />);
    expect(await may.findByRole("tab", { name: "Browser" })).toBeInTheDocument();
    may.unmount();

    const other = render(() => <SessionDrawer {...props} />);
    expect(other.queryByRole("tab", { name: "Browser" })).toBeNull();
    other.unmount();
  });
});
