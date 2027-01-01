import { createSignal } from "solid-js";
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@solidjs/testing-library";
import { MemoryRouter, Route, createMemoryHistory } from "@solidjs/router";
import MachinePicker, { MachineResize } from "./MachinePicker";
import type { MachineCatalogEntry, MachineView, ProviderAccountView } from "../api/client";

const ACCOUNT = "0b4a1f2c-3d5e-4a6b-8c9d-0e1f2a3b4c5d";

const ACCOUNTS: ProviderAccountView[] = [
  { id: ACCOUNT, kind: "aws", label: "flyco — us-east-1", linked_at_unix: 1_785_974_400 },
];

function entry(machineType: string, micros: number): MachineCatalogEntry {
  return {
    provider: "aws",
    account: ACCOUNT,
    region: "us-east-1",
    machine_type: machineType,
    os: "linux",
    capacity: { vcpus: 4, memory_mib: 16 * 1024 },
    lineage: { architecture: "x86_64", family: "m7i", generation: 7 },
    pricing: {
      kind: "metered",
      on_demand_hourly: micros,
      spot_hourly: Math.round(micros * 0.4),
      minimum: null,
      storage: { kind: "per_gib_hourly", rate: 137 },
    },
  };
}

const SMALL = entry("m7i-flex.xlarge", 151_200);
const LARGE = entry("m7i.2xlarge", 403_200);

const MACHINE: MachineView = {
  id: "6f0d2c1e-8a9b-4c3d-9e2f-1a2b3c4d5e6f",
  session: "3f2b1c9d-6a4e-4d8b-9f21-7c5a0e3b8d14",
  region: "us-east-1",
  spot: true,
  state: "running",
  hourly: 151_200,
  storage_hourly: 7_040,
  created_at_unix: 1_790_000_000,
  provider_account: ACCOUNT,
  spec: {
    provider: "aws",
    machine_type: "m7i-flex.xlarge",
    region: "us-east-1",
    disk_gib: 64,
    spot: true,
  },
};

function mount(overrides: Partial<Parameters<typeof MachineResize>[0]> = {}) {
  const onResize = vi.fn();
  const onCancel = vi.fn();
  const result = render(() => (
    <MachineResize
      catalog={[SMALL, LARGE]}
      accounts={ACCOUNTS}
      current={MACHINE}
      saving={false}
      onResize={onResize}
      onCancel={onCancel}
      {...overrides}
    />
  ));
  return { ...result, onResize, onCancel };
}

describe("MachineResize", () => {
  it("opens on the machine the session is already on", () => {
    // Not on `Choose a new type…`: the control's first reading should be
    // the truth about the session (issue #138).
    const { getByLabelText } = mount();

    expect(getByLabelText("Machine")).toHaveValue("0");
    expect(getByLabelText("Machine")).toHaveAttribute(
      "aria-valuetext",
      "m7i-flex.xlarge · 4 vCPU / 16 GiB",
    );
  });

  it("states what a resize does before it offers to do it", () => {
    const { getByText } = mount();
    expect(getByText("Restarts the machine; the disk is kept.")).toBeInTheDocument();
  });

  it("names the machine it would move to, and asks for nothing until it moves", () => {
    const { getByLabelText, getByRole, onResize } = mount();

    // The thumb has not moved, so there is no resize to ask for.
    expect(getByRole("button", { name: "Already on m7i-flex.xlarge" })).toBeDisabled();

    fireEvent.input(getByLabelText("Machine"), { target: { value: "1" } });
    const commit = getByRole("button", { name: "Resize to m7i.2xlarge" });
    expect(commit).not.toBeDisabled();

    commit.click();
    expect(onResize).toHaveBeenCalledWith("m7i.2xlarge");
  });

  it("says a resize is running rather than offering it twice", () => {
    const { getByRole } = mount({ saving: true });
    expect(getByRole("button", { name: "Resizing…" })).toBeDisabled();
  });

  it("gives the resize a way out", () => {
    const { getByRole, onCancel } = mount();
    getByRole("button", { name: "Cancel" }).click();
    expect(onCancel).toHaveBeenCalled();
  });

  it("filters the same size on another account out of the resize", () => {
    // The catalog a caller passes may be unfiltered: a type another
    // account also sells is still not a destination this session can
    // take — the account is part of what a machine is.
    const OTHER = "11111111-2222-3333-4444-555555555555";
    const twin: MachineCatalogEntry = {
      ...LARGE,
      account: OTHER,
    };
    const { getByLabelText } = mount({ catalog: [SMALL, LARGE, twin] });
    // Two detents on the machine's own account — not three.
    expect(getByLabelText("Machine")).toHaveAttribute("max", "1");
  });

  it("prices the detent the way the machine is actually billed", () => {
    // The machine holds on-demand capacity, so the line under the track
    // quotes the on-demand rate rather than the spot one.
    const { getByText } = mount({ current: { ...MACHINE, spot: false } });
    expect(getByText("$0.15/hr")).toBeInTheDocument();
  });

  it("never commits to a replacement when the picked size disappears", () => {
    // The catalog answer that arrives mid-review is the truth now — a
    // held pick that left the catalog commits to nothing.
    const [catalog, setCatalog] = createSignal<MachineCatalogEntry[]>([SMALL, LARGE]);
    const onResize = vi.fn();
    const { getByLabelText, getByRole, queryByLabelText } = render(() => (
      <MachineResize
        catalog={catalog()}
        accounts={ACCOUNTS}
        current={MACHINE}
        saving={false}
        onResize={onResize}
        onCancel={vi.fn()}
      />
    ));

    fireEvent.input(getByLabelText("Machine"), { target: { value: "1" } });
    setCatalog([SMALL]);

    expect(getByRole("button", { name: "Size no longer offered" })).toBeDisabled();
    // The slider with its stale detent is gone — a way back, not a
    // silent move.
    expect(queryByLabelText("Machine")).not.toBeInTheDocument();
    expect(onResize).not.toHaveBeenCalled();
  });
});

describe("MachinePicker, before the catalog has been read", () => {
  function mountPicker(pending: string | undefined, catalog: MachineCatalogEntry[]) {
    return render(() => (
      <MachinePicker
        catalog={catalog}
        accounts={ACCOUNTS}
        spot={true}
        chosenKey={null}
        onChoose={vi.fn()}
        pending={pending}
      />
    ));
  }

  it("says what flyco is doing instead of showing empty controls", () => {
    // An account nobody has read offers no machine, no region and no
    // architecture — so every `Advanced` select would be empty, and the
    // empty-track sentence would tell the user to try another region that
    // is not offered either. Both are claims about an account that has not
    // been read (owner's screenshot, 2026-09-05).
    const { getByText, queryByText, queryByLabelText } = mountPicker(
      "Reading your AWS account\u2019s machines\u2026",
      [],
    );

    expect(getByText("Reading your AWS account\u2019s machines\u2026")).toBeInTheDocument();
    expect(queryByText(/offers no machine/)).not.toBeInTheDocument();
    expect(queryByLabelText("Machine")).not.toBeInTheDocument();
    for (const filter of ["Account", "Region", "Architecture", "OS"]) {
      expect(queryByText(filter)).not.toBeInTheDocument();
    }
  });

  it("states the refusal once the account has been read and offers nothing", () => {
    const { getByText } = mountPicker(undefined, []);
    expect(getByText(/offers no machine/)).toBeInTheDocument();
  });
});

describe("MachinePicker's codespaces hint", () => {
  const LINKED: ProviderAccountView[] = [
    ...ACCOUNTS,
    {
      id: "9c8b7a6f-5e4d-3c2b-1a09-8f7e6d5c4b3a",
      kind: "codespaces",
      label: "lexoliu",
      linked_at_unix: 1_785_974_400,
    },
  ];

  function mountHinted(accounts: ProviderAccountView[], codespaceHint = true) {
    const history = createMemoryHistory();
    history.set({ value: "/", replace: true, scroll: false });
    return render(() => (
      <MemoryRouter history={history}>
        <Route
          path="/"
          component={() => (
            <MachinePicker
              catalog={[SMALL, LARGE]}
              accounts={accounts}
              spot={true}
              chosenKey={null}
              onChoose={vi.fn()}
              codespaceHint={codespaceHint}
            />
          )}
        />
      </MemoryRouter>
    ));
  }

  it("offers the link when no codespaces account is linked", () => {
    const { getByRole, getByText } = mountHinted(ACCOUNTS);
    expect(getByText(/free hours every month/)).toBeInTheDocument();
    expect(getByRole("link", { name: "Link GitHub" })).toHaveAttribute(
      "href",
      "/connect/compute",
    );
  });

  it("stays silent once one is", () => {
    const { queryByText } = mountHinted(LINKED);
    expect(queryByText(/free hours every month/)).not.toBeInTheDocument();
  });

  it("stays out of a resize, where linking is not the question", () => {
    const { queryByText } = mount();
    expect(queryByText(/free hours every month/)).not.toBeInTheDocument();
  });
});
