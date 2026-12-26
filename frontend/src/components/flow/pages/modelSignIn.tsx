/**
 * A ChatGPT or Grok device sign-in, on one page.
 *
 * The code is requested as the page opens, shown with the vendor's approval
 * link, and approval moves the flow on by itself. xAI may supply a URL
 * with the code already filled in; OpenAI may refuse the flow entirely
 * until the account switches device authorization on, which is the one
 * failure the person can fix themselves and so gets its own state.
 */
import { Show, createSignal, onCleanup, onMount } from "solid-js";
import CopyButton from "../../CopyButton";
import ProblemNotice from "../../ProblemNotice";
import { useReadiness } from "../../Readiness";
import { pollModelOauth, startModelOauth } from "../../../api/client";
import {
  CHATGPT_SECURITY_SETTINGS_URL,
  IDLE,
  isPastDeadline,
  nextSignIn,
  pollDelayMs,
  rateLimitedWaitSeconds,
  type ModelAttempt,
  type ModelSignIn as SignIn,
  type ModelSignInEvent,
} from "../../../lib/modelDevice";
import type { PageComponent, Primary } from "../page";
import { MODEL_PRODUCT } from "./models";
import { ExternalLink, QuietLink, Waiting } from "./shared";
import styles from "./pages.module.css";

/** What an external approval URL is called on its link. */
function displayUrl(url: string): string {
  try {
    const parsed = new URL(url);
    return `${parsed.host}${parsed.pathname === "/" ? "" : parsed.pathname}`;
  } catch {
    return url;
  }
}

export const ModelSignInPage: PageComponent<{
  id: "model-sign-in";
  provider: "openai" | "xai";
  agent?: "codex";
}> = (props) => {
  const readiness = useReadiness();
  const [signIn, setSignIn] = createSignal<SignIn>(IDLE);

  let timer: ReturnType<typeof setTimeout> | undefined;
  let closed = false;

  onCleanup(() => {
    closed = true;
    clearTimeout(timer);
  });

  function transition(event: ModelSignInEvent): SignIn {
    const next = nextSignIn(signIn(), event);
    setSignIn(next);
    return next;
  }

  function schedule(state: SignIn): void {
    clearTimeout(timer);
    const delay = pollDelayMs(state, Date.now());
    if (closed) {
      return;
    }
    if (delay === null) {
      if (state.step === "waiting") {
        transition({ kind: "deadline" });
      }
      return;
    }
    timer = setTimeout(() => void ask(), delay);
  }

  async function ask(): Promise<void> {
    const state = signIn();
    if (closed || state.step !== "waiting") {
      return;
    }
    if (isPastDeadline(state, Date.now())) {
      transition({ kind: "deadline" });
      return;
    }
    try {
      const outcome = await pollModelOauth(state.attempt.attemptId);
      if (closed) {
        return;
      }
      if (outcome.state === "linked") {
        transition({ kind: "linked" });
        // Readiness sees the new account before the flow advances, so a
        // page that reads it on the next stage never catches it stale.
        await readiness.refresh();
        if (closed) {
          return;
        }
        const agent = props.page.agent;
        if (agent !== undefined) {
          // The link answers both questions at once: the model
          // subscription is recorded, and the agent it signs in — the
          // projection the backend laid down over the same grant — is
          // what `finishLink` marks linked.
          props.record({
            models: {
              ...props.state().answers.models,
              [props.page.provider]: outcome.account,
            },
          });
          const projection = readiness
            .harness()
            .find(
              (account) =>
                account.harness === agent &&
                account.model_account_id === outcome.account.id,
            );
          if (projection !== undefined) {
            props.linked(agent, projection);
            return;
          }
          // The row still holds a credential of its own — an API key, or
          // a dual-linked grant the migration kept native-only — so this
          // link did not sign the agent in. The subscription is still
          // recorded; the link just isn't claimed for it.
        }
        props.linkedModel(props.page.provider, outcome.account);
        return;
      }
      schedule(
        transition({
          kind: "pending",
          intervalSeconds: outcome.intervalSeconds,
        }),
      );
    } catch (error) {
      if (closed) {
        return;
      }
      // A short-window 429 is a wait, not the end of the sign-in. Honour the
      // header before asking again, and never sooner than the vendor's own
      // interval; an hours-long budget exhaustion remains the failure it is.
      const wait = rateLimitedWaitSeconds(error);
      if (wait !== null && state.step === "waiting") {
        schedule(
          transition({
            kind: "pending",
            intervalSeconds: Math.max(wait, state.attempt.intervalSeconds),
          }),
        );
        return;
      }
      transition({ kind: "failed", error });
    }
  }

  /** Asks the vendor for a code and starts waiting on it. */
  async function requestCode(): Promise<void> {
    clearTimeout(timer);
    transition({ kind: "start" });
    try {
      const started = await startModelOauth(props.page.provider);
      if (closed) {
        return;
      }
      const attempt: ModelAttempt = {
        attemptId: started.attempt_id,
        userCode: started.user_code,
        verificationUrl: started.verification_url,
        verificationUrlComplete: started.verification_url_complete ?? null,
        intervalSeconds: started.interval_seconds,
        expiresAtUnix: started.expires_at_unix,
      };
      schedule(transition({ kind: "started", attempt }));
    } catch (error) {
      if (!closed) {
        transition({ kind: "failed", error });
      }
    }
  }

  // Requested as the page opens: the code *is* the page, and a button whose
  // only job is to reveal the one thing on the screen would be a step
  // asking the user to confirm they meant to be here.
  onMount(() => {
    void requestCode();
  });

  const waiting = () =>
    signIn().step === "waiting"
      ? (signIn() as Extract<SignIn, { step: "waiting" }>)
      : null;
  const failed = () =>
    signIn().step === "failed"
      ? (signIn() as Extract<SignIn, { step: "failed" }>)
      : null;

  const expired = () =>
    signIn().step === "expired"
      ? (signIn() as Extract<SignIn, { step: "expired" }>)
      : null;

  const primary = (): Primary => {
    const product = MODEL_PRODUCT[props.page.provider];
    switch (signIn().step) {
      case "expired":
        return {
          label: "Get a new code",
          busy: `Asking ${product}…`,
          disabled: null,
          onClick: requestCode,
        };
      case "blocked":
      case "failed":
        return {
          label: "Try again",
          busy: `Asking ${product}…`,
          disabled: null,
          onClick: requestCode,
        };
      case "idle":
      case "starting":
        return {
          label: "Next",
          disabled: `Asking ${product} for a code…`,
          onClick: () => undefined,
        };
      case "waiting":
      case "linked":
        return {
          label: "Next",
          disabled: "Approve the code in the browser to continue",
          onClick: () => undefined,
        };
    }
  };

  return {
    title: `Link ${props.page.agent === "codex" ? "Codex" : MODEL_PRODUCT[props.page.provider]}`,
    body: (
      <>
        <Show when={waiting()}>
          {(active) => (
            <>
              <div class={styles.codeRow}>
                <span class={styles.code} aria-label="One-time code">
                  {active().attempt.userCode}
                </span>
                <CopyButton
                  value={active().attempt.userCode}
                  label="Copy code"
                  class={styles.pill}
                />
              </div>
              <ExternalLink
                href={active().attempt.verificationUrlComplete ?? active().attempt.verificationUrl}
              >
                Open {displayUrl(active().attempt.verificationUrl)}
              </ExternalLink>
              <Waiting>Waiting for approval</Waiting>
            </>
          )}
        </Show>

        <Show when={signIn().step === "idle" || signIn().step === "starting"}>
          <div
            class={`${styles.skeleton} ${styles.skeletonCommand}`}
            aria-label={`Asking ${MODEL_PRODUCT[props.page.provider]} for a code`}
          />
        </Show>

        <Show when={expired()}>
          {(state) => <p class={styles.hint}>Code {state().attempt.userCode} expired</p>}
        </Show>

        <Show when={signIn().step === "blocked"}>
          <div class={styles.notice}>
            <p class={styles.hint}>Device sign-in is off</p>
            <ExternalLink href={CHATGPT_SECURITY_SETTINGS_URL}>
              Open ChatGPT security settings
            </ExternalLink>
          </div>
        </Show>

        <Show when={failed()}>
          {(failure) => <ProblemNotice error={failure().error} />}
        </Show>

        <Show when={props.page.agent === "codex"}>
          <QuietLink
            onClick={() =>
              props.advance({
                routes: { ...props.state().answers.routes, codex: "api-key" },
              })
            }
          >
            Use an API key instead
          </QuietLink>
        </Show>
      </>
    ),
    primary,
  };
};
