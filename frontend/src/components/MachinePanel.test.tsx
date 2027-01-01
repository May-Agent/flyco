import { describe, expect, it, vi } from "vitest";
import { render } from "@solidjs/testing-library";
import MachinePanel from "./MachinePanel";
import type { MachineView } from "../api/client";

const MACHINE: MachineView = {
  id: "m-1",
  session: "s-1",
  region: "us-east-1",
  spot: true,
  state: "running",
  hourly: 151_200,
  storage_hourly: 7_040,
  created_at_unix: 1_790_000_000,
  provider_account: "acct-aws",
  spec: {
    provider: "aws",
    machine_type: "m7i-flex.xlarge",
    region: "us-east-1",
    disk_gib: 64,
    spot: true,
  },
};

describe("MachinePanel", () => {
  it("lays out provider, region, capacity, and rate in structured rows instead of a middot pile", () => {
    const { getByText, queryByText } = render(() => (
      <MachinePanel sessionId="s-1" machine={MACHINE} onChanged={vi.fn()} />
    ));

    expect(getByText("m7i-flex.xlarge")).toBeInTheDocument();
    expect(getByText("Provider")).toBeInTheDocument();
    expect(getByText("AWS")).toBeInTheDocument();
    // The linked account has its own row beside the provider.
    expect(getByText("Account")).toBeInTheDocument();
    expect(getByText("acct-aws")).toBeInTheDocument();
    expect(getByText("Region")).toBeInTheDocument();
    expect(getByText("us-east-1")).toBeInTheDocument();
    expect(getByText("Capacity")).toBeInTheDocument();
    expect(getByText("Spot")).toBeInTheDocument();
    expect(getByText("Rate")).toBeInTheDocument();
    expect(getByText("$0.15/hr")).toBeInTheDocument();
    expect(queryByText(/AWS · us-east-1/)).toBeNull();
  });

  it("shows Stop on a running machine and never Start", () => {
    const { getByRole, queryByRole } = render(() => (
      <MachinePanel sessionId="s-1" machine={MACHINE} onChanged={vi.fn()} />
    ));
    expect(getByRole("button", { name: "Stop" })).toBeInTheDocument();
    expect(queryByRole("button", { name: "Start" })).toBeNull();
  });

  it("shows Start on a deallocated machine and never Stop", () => {
    const { getByRole, queryByRole } = render(() => (
      <MachinePanel
        sessionId="s-1"
        machine={{ ...MACHINE, state: "deallocated" }}
        onChanged={vi.fn()}
      />
    ));
    expect(getByRole("button", { name: "Start" })).toBeInTheDocument();
    expect(queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it("asks the catalog scoped to the machine's own account, region and runtime", async () => {
    const base = vi.mocked(fetch).getMockImplementation();
    const asked: string[] = [];
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/machines/catalog") {
        asked.push(url.search);
      }
      return base!(input, init);
    });
    render(() => (
      <MachinePanel sessionId="s-1" machine={MACHINE} onChanged={vi.fn()} />
    ));
    await vi.waitFor(() => expect(asked).toHaveLength(1));
    expect(asked[0]).toContain("provider=aws");
    expect(asked[0]).toContain("account=acct-aws");
    expect(asked[0]).toContain("region=us-east-1");
    expect(asked[0]).toContain("runtime=vm");
  });

  it("offers Resize only while a real other size on its axes exists", () => {
    // The default fixture's catalog is empty — nothing to move to, so
    // the button offers nothing.
    const { queryByRole } = render(() => (
      <MachinePanel sessionId="s-1" machine={MACHINE} onChanged={vi.fn()} />
    ));
    expect(queryByRole("button", { name: "Resize" })).toBeNull();
  });

  it("opens the resize slider once the catalog arrives, not before", async () => {
    // `/resize` asked while the catalog was still out — the request is
    // held, and the slider lands when the offers do.
    const base = vi.mocked(fetch).getMockImplementation();
    let resolveCatalog: ((response: Response) => void) | null = null;
    vi.mocked(fetch).mockImplementation((input, init) => {
      const url = new URL(String(input instanceof Request ? input.url : input));
      if (url.pathname === "/v1/machines/catalog") {
        return new Promise<Response>((resolve) => {
          resolveCatalog = resolve;
        });
      }
      return base!(input, init);
    });
    // The panel's section is itself labelled Machine — the slider is
    // the role that only the resize control renders.
    const { getByRole, queryByRole } = render(() => (
      <MachinePanel sessionId="s-1" machine={MACHINE} onChanged={vi.fn()} openResize={1} />
    ));
    expect(queryByRole("slider", { name: "Machine" })).toBeNull();

    resolveCatalog!(
      new Response(
        JSON.stringify({
          entries: [
            {
              provider: "aws",
              account: "acct-aws",
              region: "us-east-1",
              machine_type: "m7i-flex.xlarge",
              os: "linux",
              capacity: { vcpus: 4, memory_mib: 16_384 },
              lineage: { architecture: "x86_64", family: "m7i", generation: 7 },
              pricing: {
                kind: "metered",
                on_demand_hourly: 151_200,
                spot_hourly: 60_000,
                minimum: null,
                storage: { kind: "per_gib_hourly", rate: 137 },
              },
            },
            {
              provider: "aws",
              account: "acct-aws",
              region: "us-east-1",
              machine_type: "m7i.2xlarge",
              os: "linux",
              capacity: { vcpus: 8, memory_mib: 32_768 },
              lineage: { architecture: "x86_64", family: "m7i", generation: 7 },
              pricing: {
                kind: "metered",
                on_demand_hourly: 403_200,
                spot_hourly: 160_000,
                minimum: null,
                storage: { kind: "per_gib_hourly", rate: 137 },
              },
            },
          ],
          pending_accounts: [],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      ),
    );
    await vi.waitFor(() =>
      expect(getByRole("slider", { name: "Machine" })).toBeInTheDocument(),
    );
  });

  it("carries no actions onto a machine that is not this session's", () => {
    // The view the page hands down may name another session's machine —
    // nothing on the panel may act on it.
    const { queryByRole } = render(() => (
      <MachinePanel
        sessionId="s-1"
        machine={{ ...MACHINE, session: "s-2" }}
        onChanged={vi.fn()}
      />
    ));
    expect(queryByRole("button", { name: "Start" })).toBeNull();
    expect(queryByRole("button", { name: "Stop" })).toBeNull();
    expect(queryByRole("button", { name: "Resize" })).toBeNull();
  });
});
