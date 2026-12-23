/**
 * Settings → Models.
 *
 * ChatGPT and Grok are provider rows rather than agent cards because the
 * credential is harness-independent. Linking itself is the one connection
 * flow embedded in the pane, never a second wizard implementation.
 */
import { For, Show, createSignal } from "solid-js";
import { ArrowLeft } from "lucide-solid";
import {
  unlinkModelAccount,
  type ModelAccountView,
  type ModelProvider,
} from "../../api/client";
import ConfirmDialog from "../../components/ConfirmDialog";
import Flow from "../../components/flow/Flow";
import Logomark, { OPENAI_MARK, XAI_MARK, type Mark } from "../../components/Logomark";
import ProblemNotice from "../../components/ProblemNotice";
import { linkedModels } from "../../lib/flow";
import { useReadiness } from "../../components/Readiness";
import { cx } from "../../lib/cx";
import styles from "./Settings.module.css";

interface Provider {
  provider: ModelProvider;
  product: string;
  mark: Mark;
}

const PROVIDERS: readonly Provider[] = [
  { provider: "openai", product: "ChatGPT", mark: OPENAI_MARK },
  { provider: "xai", product: "Grok", mark: XAI_MARK },
];

export default function ModelsSection() {
  const readiness = useReadiness();
  const accounts = () => readiness.models();
  const refetch = () => readiness.refresh();
  const [connecting, setConnecting] = createSignal<ModelProvider | null>(null);
  const [unlinking, setUnlinking] = createSignal<ModelAccountView | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [actionError, setActionError] = createSignal<unknown>(null);

  const accountFor = (provider: ModelProvider) =>
    accounts()?.find((account) => account.provider === provider);
  async function unlink(id: ModelAccountView["id"]): Promise<void> {
    setBusy(true);
    setActionError(null);
    try {
      await unlinkModelAccount(id);
      setUnlinking(null);
      await refetch();
    } catch (error) {
      setActionError(error);
    } finally {
      setBusy(false);
    }
  }

  return (
    <section class={styles.section}>
      <Show
        when={connecting()}
        fallback={
          <>
            <header class={styles.sectionHead}>
              <h2>Models</h2>
            </header>
            <ProblemNotice
              error={readiness.error()}
              action={{ label: "Retry", onClick: () => void refetch() }}
            />

            <Show when={!readiness.loading() && readiness.error() === undefined}>
              <div class={styles.insetList}>
                <For each={PROVIDERS}>
                  {(choice) => {
                    const account = () => accountFor(choice.provider);
                    return (
                      <div class={styles.insetRow}>
                        <div class={styles.insetRowBar}>
                          <span class={styles.mark}>
                            <Logomark mark={choice.mark} size={18} />
                          </span>
                          <div class={styles.identity}>
                            <div class={styles.identityInline}>
                              <span class={styles.cardTitle}>{choice.product}</span>
                              <span
                                class={cx(
                                  styles.status,
                                  account() !== undefined && styles.statusOn,
                                )}
                              >
                                {account() === undefined ? "Not linked" : "Linked"}
                              </span>
                            </div>
                            <Show when={account()}>
                              {(linked) => <span class={styles.cardMeta}>{linked().label}</span>}
                            </Show>
                          </div>
                          <div class={styles.actions}>
                            <button
                              type="button"
                              class={styles.pill}
                              onClick={() => setConnecting(choice.provider)}
                            >
                              {account() === undefined ? "Connect" : "Relink"}
                            </button>
                            <Show when={account()}>
                              {(linked) => (
                                <button
                                  type="button"
                                  class={styles.pillDanger}
                                  disabled={busy()}
                                  onClick={() => {
                                    setActionError(null);
                                    setUnlinking(linked());
                                  }}
                                >
                                  Unlink
                                </button>
                              )}
                            </Show>
                          </div>
                        </div>

                        <Show when={account() && unlinking()?.id === account()?.id}>
                          <Show when={unlinking()}>
                            {(linked) => (
                              <ConfirmDialog
                                title={`Unlink ${linked().label}?`}
                                body="Flyco forgets this credential. Signing in again links it back."
                                confirmLabel="Unlink"
                                cancelLabel="Keep it"
                                busy={busy()}
                                onConfirm={() => void unlink(linked().id)}
                                onCancel={() => setUnlinking(null)}
                              >
                                <ProblemNotice error={actionError()} />
                              </ConfirmDialog>
                            )}
                          </Show>
                        </Show>
                      </div>
                    );
                  }}
                </For>
              </div>
            </Show>
          </>
        }
      >
        {(provider) => (
          <>
            <header class={styles.sectionHeadStack}>
              <button
                type="button"
                class={cx(styles.backLink, styles.backButton)}
                onClick={() => setConnecting(null)}
              >
                <ArrowLeft size={14} aria-hidden="true" />
                Back to Models
              </button>
            </header>
            <Flow
              embedded
              stages={["model"]}
              models={[provider()]}
              answers={{ models: linkedModels(accounts() ?? []) }}
              // The sign-in page already refreshed readiness as the link
              // landed — refreshing again here asks for the same list twice.
              onDone={() => setConnecting(null)}
              onLeave={() => setConnecting(null)}
            />
          </>
        )}
      </Show>
    </section>
  );
}
