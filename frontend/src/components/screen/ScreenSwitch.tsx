/**
 * The switch that turns a session's desktop on and off.
 *
 * `computer_use` is a session flag, not a stream option, so flipping it
 * is a PATCH on the session — which means it asks first. The question
 * is armed immutably against the session id and direction it was
 * pressed under: a prop change under a waiting confirm — another
 * client flipped the flag, the session switched — retires it instead
 * of submitting against the wrong state.
 */
import { createEffect, createSignal, onCleanup, Show } from "solid-js";
import ConfirmDialog from "../ConfirmDialog";
import styles from "./ScreenPanel.module.css";

export interface ScreenSwitchProps {
  /** The session whose `computer_use` the switch flips. */
  sessionId: string;
  /** Whether the flag is currently on. */
  enabled: boolean;
  /** A parent that forbids the flip right now (a live stream, a busy
   *  takeover) disables the arm rather than hiding the switch. */
  disabled?: boolean | undefined;
  /** Performs the change; resolves when the server has confirmed it. */
  onComputerUse: (sessionId: string, enabled: boolean) => Promise<void>;
  /** Where a refused or failed change is reported. */
  onError: (failure: unknown) => void;
}

/** The ask the button armed — a snapshot, never re-read. */
interface Arm {
  id: string;
  enabled: boolean;
}

export default function ScreenSwitch(props: ScreenSwitchProps) {
  const [arm, setArm] = createSignal<Arm>();
  const [busy, setBusy] = createSignal(false);
  let unmounted = false;
  onCleanup(() => {
    unmounted = true;
  });

  // Whatever the arm was pressed for must still be true for it to
  // submit: the same session, the flag still the other way, the switch
  // still allowed.
  createEffect(() => {
    const pending = arm();
    if (
      pending !== undefined &&
      (pending.id !== props.sessionId ||
        pending.enabled === props.enabled ||
        props.disabled === true)
    ) {
      setArm(undefined);
    }
  });

  async function confirm(): Promise<void> {
    const pending = arm();
    if (
      pending === undefined ||
      busy() ||
      pending.id !== props.sessionId ||
      pending.enabled === props.enabled ||
      props.disabled === true
    ) {
      return;
    }
    setBusy(true);
    try {
      await props.onComputerUse(pending.id, pending.enabled);
      if (!unmounted) {
        setArm((current) => (current === pending ? undefined : current));
      }
    } catch (failure) {
      if (!unmounted && arm() === pending && pending.id === props.sessionId) {
        props.onError(failure);
        setArm((current) => (current === pending ? undefined : current));
      }
    } finally {
      if (!unmounted) {
        setBusy(false);
      }
    }
  }

  return (
    <>
      <button
        type="button"
        class={styles.drive}
        disabled={props.disabled === true || busy()}
        onClick={() =>
          setArm({ id: props.sessionId, enabled: !props.enabled })
        }
      >
        {props.enabled ? "Disable screen" : "Enable screen"}
      </button>
      <Show when={arm()}>
        {(pending) => (
          <ConfirmDialog
            title={pending().enabled ? "Enable screen?" : "Disable screen?"}
            body={pending().id}
            confirmLabel={pending().enabled ? "Enable" : "Disable"}
            tone={pending().enabled ? "affirm" : "danger"}
            busy={busy()}
            onConfirm={() => void confirm()}
            onCancel={() => { if (!busy()) setArm(undefined); }}
          />
        )}
      </Show>
    </>
  );
}
