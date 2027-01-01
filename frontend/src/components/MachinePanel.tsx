import { Show, createEffect, createMemo, createSignal, on } from "solid-js";
import { createQuery } from "../lib/query";
import { MachineResize } from "./MachinePicker";
import ProblemNotice from "./ProblemNotice";
import {
  getMachineCatalog,
  listProviders,
  resizeSessionMachine,
  startSessionMachine,
  stopSessionMachine,
} from "../api/client";
import type { MachineCatalogEntry, MachineView } from "../api/client";
import {
  MACHINE_STATE_LABEL,
  capacityLabel,
  hourlyLabel,
  runtimeOf,
  resizeEntries,
  shortMachineType,
} from "../lib/machines";
import { cx } from "../lib/cx";
import { formatUsd } from "../lib/money";
import { PROVIDER_LABEL } from "../lib/providers";
import styles from "./MachinePanel.module.css";

export interface MachinePanelProps {
  sessionId: string;
  /**
   * The machine the panel acts on, owned by the page.
   *
   * Queries share no cache, so a panel that fetched its own view would
   * leave the composer's chip quoting the state the action replaced; the
   * page's copy is the one every label reads.
   */
  machine: MachineView;
  /**
   * A request to open the resize control, from `/resize` in the composer.
   *
   * The instant it was asked for, so that asking twice is two requests: a
   * user who cancelled a resize and typed `/resize` again would otherwise
   * set an unchanged signal and see nothing happen.
   */
  openResize?: number | undefined;
  /** A start/stop/resize landed, so the owning query refetches. */
  onChanged?: (() => void) | undefined;
  /**
   * Inside a popover, where the card's own border and padding would double
   * the panel's.
   */
  embedded?: boolean | undefined;
}

/**
 * The machine a session runs on: type, region, lifecycle state, whether it
 * actually holds spot capacity, and what it costs per hour — plus
 * start/stop/resize. There is no dedicated relay event for machine state
 * changes, so `onChanged` refetches after every action rather than
 * listening for one.
 */
export default function MachinePanel(props: MachinePanelProps) {
  const machine = () => props.machine;
  // The catalog scoped to this machine's own axes — provider, account,
  // region, runtime — which is also the set a resize may reach. Keyed on
  // the machine itself so a binding that changes refetches instead of
  // offering the old machine's set.
  const [catalog] = createQuery(machine, (view) =>
    getMachineCatalog({
      provider: view.spec.provider,
      account: view.provider_account,
      region: view.region,
      runtime: runtimeOf(view.spec),
    }),
  );
  // The account labels the slider's filters read; the catalog itself only
  // carries account ids.
  const [providers] = createQuery(() => listProviders());
  const [resizing, setResizing] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<unknown>(null);

  // `/resize` in the composer asks for this control, not for this tab: a
  // command that opened a drawer and left the user to find the button is a
  // command that did half of what it said (issue #138). Not deferred: the
  // request is usually what mounted this panel in the first place, and the
  // instant it carries is what makes a second `/resize` a second request.
  createEffect(
    on(
      () => props.openResize,
      (at) => {
        if (at !== undefined) {
          setResizing(true);
        }
      },
    ),
  );

  /** The linked account's label, falling back to its stable id. */
  const accountLabel = createMemo(() => {
    const account = providers()?.find(
      (linked) => linked.id === machine().provider_account,
    );
    return account?.label ?? machine().provider_account;
  });

  /** The machine belongs to this session — a stale view under a new
      session must not carry actions onto it. */
  const bound = () => machine().session === props.sessionId;

  /** The resize options this machine could actually take — one other
      type on the same axes must exist for the button to offer anything. */
  const resizable = createMemo(() =>
    resizeEntries(machine(), catalog()?.entries ?? []),
  );

  /** Resize is offered while a machine can move and a real other type
      on its axes exists to move to. */
  const canResize = createMemo(
    () =>
      bound() &&
      (machine().state === "running" || machine().state === "deallocated") &&
      resizable().some((entry) => entry.machine_type !== machine().spec.machine_type),
  );

  // A machine that changed under an open form leaves the form pointing
  // at a machine that may no longer exist — the draft goes with it.
  createEffect(
    on(
      machine,
      () => {
        setResizing(false);
      },
      { defer: true },
    ),
  );

  async function onStart(): Promise<void> {
    const session = props.sessionId;
    if (machine().session !== session) {
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await startSessionMachine(session);
      if (props.sessionId !== session) {
        return;
      }
      props.onChanged?.();
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  async function onStop(): Promise<void> {
    const session = props.sessionId;
    if (machine().session !== session) {
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await stopSessionMachine(session);
      if (props.sessionId !== session) {
        return;
      }
      props.onChanged?.();
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  async function onResize(machineType: string): Promise<void> {
    const session = props.sessionId;
    if (machine().session !== session) {
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await resizeSessionMachine(session, machineType);
      if (props.sessionId !== session) {
        return;
      }
      props.onChanged?.();
      setResizing(false);
    } catch (err) {
      setError(err);
    } finally {
      setBusy(false);
    }
  }

  /** The catalog row this machine was chosen from, for what the row lacks. */
  // The catalog row this machine was picked from, for the capacity a
  // container's opaque type name does not carry and the price the view has
  // not learned yet.
  const entry = createMemo<MachineCatalogEntry | undefined>(() =>
    resizable().find((entry) => entry.machine_type === machine().spec.machine_type),
  );

  return (
    <section class={cx(styles.panel, props.embedded === true && styles.embedded)} aria-label="Machine">
      {/* The catalog is what the resize list is built from, so its failure
          belongs here too: without it the dropdown is empty for a reason the
          panel would otherwise never give. */}
      <ProblemNotice error={catalog.error} />
      {/* One machine, said once: what it is and where it is in its life on
          the first line, where it runs and what it costs on the second. A
          session has exactly one, so this is a fact, not a list. */}
      <div class={styles.headline}>
        <span class={styles.name}>{machineName(machine(), entry())}</span>
        <span class={styles.state} data-state={machine().state}>
          {MACHINE_STATE_LABEL[machine().state]}
        </span>
      </div>
      <dl class={styles.facts}>

        <div class={styles.factRow}>
          <dt class={styles.factLabel}>Provider</dt>
          <dd>{PROVIDER_LABEL[machine().spec.provider]}</dd>
        </div>
        <div class={styles.factRow}>
          <dt class={styles.factLabel}>Account</dt>
          <dd>{accountLabel()}</dd>
        </div>
        <div class={styles.factRow}>
          <dt class={styles.factLabel}>Region</dt>
          <dd>{machine().region}</dd>
        </div>
        <Show when={machineSize(entry())}>
          {(size) => (
            <div class={styles.factRow}>
              <dt class={styles.factLabel}>Size</dt>
              <dd>{size()}</dd>
            </div>
          )}
        </Show>
        <div class={styles.factRow}>
          <dt class={styles.factLabel}>Capacity</dt>
          <dd>{machine().spot ? "Spot" : "On-demand"}</dd>
        </div>
        <div class={styles.factRow}>
          <dt class={styles.factLabel}>Rate</dt>
          <dd>{hourlyPrice(machine(), entry())}</dd>
        </div>
      </dl>
      <ProblemNotice error={error()} />
      <div class={styles.actions}>
        {/* Stop only runs while the machine does; start only answers a
            deallocated one — every other state is in motion already. */}
        <Show when={bound() && machine().state === "running"}>
          <button type="button" disabled={busy()} onClick={() => void onStop()}>
            Stop
          </button>
        </Show>
        <Show when={bound() && machine().state === "deallocated"}>
          <button type="button" disabled={busy()} onClick={() => void onStart()}>
            Start
          </button>
        </Show>
        <Show when={!resizing() && canResize()}>
          <button type="button" disabled={busy()} onClick={() => setResizing(true)}>
            Resize
          </button>
        </Show>
      </div>
      {/* The same tiered slider the home composer picks a machine with
          (docs/ux.md §7.7), on the machine this session is already on. */}
      <Show when={resizing() && canResize()}>
        <MachineResize
          catalog={catalog()?.entries ?? []}
          accounts={providers() ?? []}
          error={catalog.error ?? providers.error}
          current={machine()}
          saving={busy()}
          onResize={(machineType) => void onResize(machineType)}
          onCancel={() => setResizing(false)}
        />
      </Show>
    </section>
  );
}

/**
 * What the machine is called: the type the user picked for a virtual
 * machine, and the size for a managed container, because `aca-4x8` is
 * flyco's key and names nothing to a reader.
 */
function machineName(view: MachineView, entry: MachineCatalogEntry | undefined): string {
  if (entry !== undefined && runtimeOf(entry) === "container") {
    return "Container";
  }
  return shortMachineType(view.spec.machine_type);
}

function machineSize(entry: MachineCatalogEntry | undefined): string | null {
  return entry === undefined ? null : capacityLabel(entry);
}

function hourlyPrice(view: MachineView, entry: MachineCatalogEntry | undefined): string {
  if (view.hourly !== null && view.hourly !== undefined) {
    return `${formatUsd(view.hourly)}/hr`;
  }
  return entry === undefined ? "no metered price" : hourlyLabel(entry, view.spot);
}
