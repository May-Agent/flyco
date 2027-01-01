import { lazy, Show } from "solid-js";
import type { SessionRelay } from "../../api/relay";
import ScreenSwitch from "./ScreenSwitch";
import styles from "./ScreenPanel.module.css";

/**
 * Lazily-loaded seam for the desktop screen.
 *
 * WebCodecs setup and the SSE pump only enter the bundle once the screen
 * tab is shown: `ScreenPanelImpl` is behind `lazy()`, the same way the
 * terminal keeps xterm.js out of the session page's first paint.
 *
 * A session without `computer_use` gets the switch instead — the flag
 * the stream needs does not exist until the PATCH confirms it, so the
 * disabled pane opens no stream at all.
 */
const ScreenPanelImpl = lazy(() => import("./ScreenPanelImpl"));

export interface ScreenPanelProps {
  /** The session whose desktop this panel watches. */
  sessionId: string;
  /**
   * The session's live relay — the panel folds `desktop_state` and
   * `desktop_takeover` events out of it rather than opening a second
   * event stream of its own.
   */
  relay: SessionRelay;
  /** Whether the session's `computer_use` flag is on. */
  computerUse: boolean;
  /** Performs the session's screen enable/disable. */
  onComputerUse: (sessionId: string, enabled: boolean) => Promise<void>;
  /** Where a refused takeover or input batch is reported. */
  onError: (failure: unknown) => void;
}

export default function ScreenPanel(props: ScreenPanelProps) {
  return (
    <div class={styles.wrapper}>
      <Show
        when={props.computerUse}
        fallback={
          <div class={styles.bar}>
            <span class={styles.state}>Screen off</span>
            <ScreenSwitch
              sessionId={props.sessionId}
              enabled={false}
              onComputerUse={props.onComputerUse}
              onError={props.onError}
            />
          </div>
        }
      >
        <ScreenPanelImpl
          sessionId={props.sessionId}
          relay={props.relay}
          onComputerUse={props.onComputerUse}
          onError={props.onError}
        />
      </Show>
    </div>
  );
}
