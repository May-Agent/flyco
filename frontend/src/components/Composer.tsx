/**
 * The composer: the one primary control on the home page.
 *
 * A textarea, four chips, and a send button in one rounded container. Each
 * chip is both a readout of a decision and the way to change it (docs/ux.md
 * §5), so the page never has a settings screen standing between the user and
 * starting work — and the user types once: the prompt goes out with the
 * session and becomes its first message.
 *
 * Send is enabled only when there is something to say and all three
 * prerequisites are present. A disabled button that does not say why is a
 * dead end, so the tooltip names the missing one.
 */
import { For, Show, createEffect, createMemo, createSignal, onCleanup, untrack } from "solid-js";
import { createQuery } from "../lib/query";
import { A } from "@solidjs/router";
import {
  AlertTriangle,
  ArrowUp,
  ArrowUpToLine,
  Check,
  FolderGit2,
  Plus,
  Server,
  Wallet,
  X,
} from "lucide-solid";
import BudgetPicker, { DEFAULT_BUDGET } from "./BudgetPicker";
import ComposerShell, { isSecretCommand } from "./ComposerShell";
import MachinePicker from "./MachinePicker";
import ModelChip from "./ModelChip";
import Popover from "./Popover";
import SearchField from "./SearchField";
import RepoBranchPicker from "./RepoBranchPicker";
import Logomark, { HARNESS_MARK, PROVIDER_MARK } from "./Logomark";
import MayResume from "./MayResume";
import ProblemNotice from "./ProblemNotice";
import { useReadiness } from "./Readiness";
import {
  getDefaultMachine,
  getMachineCatalog,
  listRepos,
  type HarnessAccountView,
  type HarnessKind,
  type MachineCatalogEntry,
  type MachineDefault,
  type ModelAccountView,
  type ModelChoice,
  type ProviderAccountView,
  type RepoSummary,
} from "../api/client";
import { beginGithubLogin, githubTokenRevoked } from "../api/auth";
import { isBudgetExhausted } from "../api/events";
import { ApiProblem } from "../api/problem";
import type { MayResumePayload, NewSessionInput, NewSessionRepo } from "../api/sessions";
import { cx } from "../lib/cx";
import { HARNESS_LABEL } from "../lib/harnesses";
import { defaultChoice, optionOf } from "../lib/models";
import { MODEL_PRODUCT } from "./flow/pages/models";
import {
  MAX_RECENT_REPOS,
  recentRepos,
  rememberRepo,
  setSpotPreference,
  spotPreference,
} from "../lib/localPreferences";
import {
  CATALOG_POLL_DEADLINE_MS,
  CATALOG_POLL_SECONDS,
  billingMinimumSentence,
  capacityLabel,
  catalogNotReady,
  entryChipName,
  entryKey,
  readingMachines,
  readingMachinesShort,
  runtimeOf,
} from "../lib/machines";
import styles from "./Composer.module.css";

/**
 * The one thing to do about GitHub refusing flyco's access: authorize it
 * again, from here. The flyco session stays; only the GitHub grant is
 * renewed, and the browser comes back to this page signed in.
 */
function reconnectGithub(error: unknown): { label: string; onClick: () => void } | undefined {
  return githubTokenRevoked(error)
    ? { label: "Reconnect GitHub", onClick: () => void beginGithubLogin() }
    : undefined;
}

export interface ComposerProps {
  /** Starts the session. Rejections surface as a notice under the chips. */
  onSend: (input: NewSessionInput) => Promise<void>;
}

export default function Composer(props: ComposerProps) {
  const readiness = useReadiness();

  const [prompt, setPrompt] = createSignal("");
  /** A prepared local May resume — the dump the composer sends instead of a prompt. */
  const [resume, setResume] = createSignal<MayResumePayload | null>(null);
  /** Whether the resume picker is open — the draft locks while it is. */
  const [resumePicking, setResumePicking] = createSignal(false);
  /** A 429's `Retry-After` gates resubmission until the timer lifts it. */
  const [rateLimitedWait, setRateLimitedWait] = createSignal<string | null>(null);
  let rateLimitTimer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(rateLimitTimer));
  /**
   * The repositories the session will work across, in the order the user
   * picked them: `repos()[0]` is primary — the one the session's header
   * names.
   *
   * A `null` branch is "whatever this repository's default branch is",
   * which the control plane resolves and records. Storing the choice rather
   * than the resolved name is what keeps the two from disagreeing when the
   * repository changes under it.
   */
  const [repos, setRepos] = createSignal<NewSessionRepo[]>(
    recentRepos()[0] === undefined ? [] : [{ repo: recentRepos()[0]! }],
  );
  const [budget, setBudget] = createSignal(DEFAULT_BUDGET);
  const [spot, setSpot] = createSignal(spotPreference());
  const [chosenKey, setChosenKey] = createSignal<string | null>(null);
  const [harnessChoice, setHarnessChoice] = createSignal<HarnessKind | null>(null);
  /**
   * Where the session's agent gets its credential, in three states:
   *
   * - `undefined` — nobody picked: native when a linked account drives
   *   this harness, the first compatible model account otherwise.
   * - `null` — the user picked native, explicitly.
   * - a model account's id — the user picked that subscription.
   *
   * A picked id is never quietly replaced: if a refresh drops the
   * account it names, the composer blocks on a reselection rather than
   * signing the session into a different account.
   */
  const [source, setSource] = createSignal<string | null | undefined>(undefined);
  // `null` is "whatever the agent runs by default", resolved against the
  // chosen account's list at send time; a choice is kept only while the
  // list it was made against is still the one on the chip.
  const [modelChoice, setModelChoice] = createSignal<ModelChoice | null>(null);
  const [sending, setSending] = createSignal(false);
  const [error, setError] = createSignal<unknown>(null);
  const [catalogTimedOut, setCatalogTimedOut] = createSignal(false);

  // The machine flyco would pick, re-asked when the spot preference moves:
  // spot changes both the price and, potentially, which type is cheapest.
  //
  // Neither request is made until compute is linked, for the same reason
  // the shell does not load readiness while signed out (see
  // components/Readiness.tsx): with no account there is no catalog to merge
  // and no default to name, so asking produces an error whose only possible
  // rendering is "link an account" — which the chip already says.
  const [automatic, { refetch: reaskDefault }] = createQuery(
    () => (readiness.compute().length > 0 ? spot() : undefined),
    (wanted: boolean) => getDefaultMachine(wanted),
  );
  // The whole curated catalog, not just Linux: the slider's `Advanced`
  // disclosure offers architecture and OS, and curation groups by both — so
  // filtering here is exactly what filtering on the server would have done,
  // one request instead of one per combination.
  const [catalog, { refetch: reaskCatalog }] = createQuery(
    () => (readiness.compute().length > 0 ? true : undefined),
    () => getMachineCatalog(),
  );

  /** The entries every account that has been read can offer. */
  const entries = createMemo<MachineCatalogEntry[]>(() => catalog()?.entries ?? []);

  /**
   * The linked accounts flyco has not finished reading, as their vendors.
   *
   * Three things mean the same wait and are said the same way: the catalog
   * naming accounts it has not read, the first request still being in
   * flight, and `GET /v1/machines/default` refusing with `catalog-not-ready`
   * because every account is still being read.
   */
  const pendingKinds = createMemo(() => {
    const linked = readiness.compute();
    if (linked.length === 0) {
      return [];
    }
    const answered = catalog();
    if (answered === undefined) {
      return catalog.error === undefined ? linked.map((account) => account.kind) : [];
    }
    const waiting = new Set(answered.pending_accounts);
    const named = linked.filter((account) => waiting.has(account.id));
    return named.length > 0 || !catalogNotReady(automatic.error)
      ? named.map((account) => account.kind)
      : linked.map((account) => account.kind);
  });

  const isCatalogPending = createMemo(() => pendingKinds().length > 0);

  /** The one sentence a pending catalog shows, or `null` once it is read. */
  const pending = createMemo(() =>
    pendingKinds().length === 0
      ? null
      : catalogTimedOut()
        ? "Could not finish reading machines."
        : readingMachines(pendingKinds()),
  );

  /** The same wait, in the few words the chip has room for. */
  const pendingShort = createMemo(() =>
    pendingKinds().length === 0
      ? null
      : catalogTimedOut()
        ? "Catalog timed out"
        : readingMachinesShort(pendingKinds()),
  );

  const [catalogRetryNonce, setCatalogRetryNonce] = createSignal(0);

  function retryCatalog(): void {
    setCatalogTimedOut(false);
    setCatalogRetryNonce((n) => n + 1);
    void reaskCatalog();
    void reaskDefault();
  }

  // A pending catalog ends by itself, seconds later, so the screen asks
  // again up to a finite deadline rather than polling forever, honoring
  // Retry-After on 429 and stopping on budget exhaustion.
  createEffect(() => {
    catalogRetryNonce();
    if (!isCatalogPending()) {
      return;
    }
    setCatalogTimedOut(false);
    const until = Date.now() + CATALOG_POLL_DEADLINE_MS;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let active = true;

    const schedule = (): void => {
      if (!active) {
        return;
      }
      const err = untrack(
        () => catalog.error ?? (catalogNotReady(automatic.error) ? undefined : automatic.error),
      );
      if (isBudgetExhausted(err)) {
        return;
      }
      if (Date.now() >= until) {
        setCatalogTimedOut(true);
        return;
      }
      const retryAfterMs = err instanceof ApiProblem ? (err.retryAfterMs ?? 0) : 0;
      const delay = Math.max(CATALOG_POLL_SECONDS * 1000, retryAfterMs);
      timer = setTimeout(() => {
        timer = undefined;
        if (!active) {
          return;
        }
        if (Date.now() >= until) {
          setCatalogTimedOut(true);
          return;
        }
        void Promise.all([reaskCatalog(), reaskDefault()]).finally(() => {
          if (!active) {
            return;
          }
          if (Date.now() >= until) {
            setCatalogTimedOut(true);
            return;
          }
          schedule();
        });
      }, delay);
    };

    schedule();
    onCleanup(() => {
      active = false;
      if (timer !== undefined) {
        clearTimeout(timer);
      }
    });
  });

  /**
   * Why there is no machine, when that is a failure.
   *
   * `catalog-not-ready` is deliberately not one: it is the wait, it is
   * already on screen as a sentence, and rendering it as a problem would
   * tell the user something is wrong when nothing is.
   */
  const machineError = createMemo(() => {
    const failure = catalog.error ?? automatic.error;
    return catalogNotReady(failure) ? undefined : failure;
  });

  /**
   * The agents a session can open on: every linked native harness plus
   * every harness a usable model account names, deduplicated. Pi and May
   * appear here only through an account — they take no native credential.
   */
  const agents = createMemo<HarnessKind[]>(() => [
    ...new Set<HarnessKind>([
      ...readiness.harness().map((account) => account.harness),
      ...readiness
        .models()
        .filter((account) => account.models.length > 0)
        .flatMap((account) => account.harnesses),
    ]),
  ]);

  /** The harness a session opens on: the pick while it is still offered. */
  const harness = createMemo<HarnessKind>(() => {
    const offered = agents();
    const wanted = harnessChoice();
    if (wanted !== null && offered.includes(wanted)) {
      return wanted;
    }
    return offered[0] ?? "claude_code";
  });

  // An implicit harness change — the account list arriving, an agent
  // unlinking — resets resume state exactly like a deliberate switch.
  createEffect(() => {
    if (harness() !== "may") {
      setResume(null);
      setResumePicking(false);
    }
  });

  /** The native account the chosen agent would run on, when linked. */
  const nativeAccount = createMemo(
    () =>
      readiness.harness().find((account) => account.harness === harness()) ??
      undefined,
  );

  /**
   * The model subscriptions that can drive the chosen agent — minus the
   * one the agent's own row already projects. A projected Codex row *is*
   * its ChatGPT account: listing the account again as a separate source
   * would offer the same grant twice, and the native pick keeps the
   * direct path.
   */
  const compatibleAccounts = createMemo(() =>
    readiness
      .models()
      .filter(
        (account) =>
          account.models.length > 0 &&
          account.harnesses.some((kind) => kind === harness()) &&
          account.id !== nativeAccount()?.model_account_id,
      ),
  );

  /**
   * The credential the session binds to, resolved from `source`.
   *
   * `undefined` falls back in order — native for this harness, the first
   * compatible account — while a picked id is looked up and stays what it
   * is even when the lookup comes back empty: a vanished account is a
   * blocker, not a reselection.
   */
  const resolved = createMemo<ModelAccountView | "native" | "missing" | "none">(() => {
    const picked = source();
    if (picked === undefined) {
      if (nativeAccount() !== undefined) {
        return "native";
      }
      return compatibleAccounts()[0] ?? "none";
    }
    if (picked === null) {
      return "native";
    }
    return compatibleAccounts().find((account) => account.id === picked) ?? "missing";
  });

  /**
   * The shared subscription a projected native row references — its
   * catalog can know models the agent's own list has not caught up to.
   */
  const projected = createMemo(() =>
    readiness
      .models()
      .find((account) => account.id === nativeAccount()?.model_account_id),
  );

  /**
   * The models the chosen source offers — the account's catalog, or for
   * a native source the agent's list plus whatever only the projected
   * ChatGPT catalog knows. Extras join non-default so the native list's
   * own default keeps its place.
   */
  const models = createMemo(() => {
    const where = resolved();
    if (where === "native") {
      const native = nativeAccount()?.models ?? [];
      const extras = (projected()?.models ?? [])
        .filter((extra) => !native.some((model) => model.id === extra.id))
        .map((extra) => ({ ...extra, is_default: false }));
      return [...native, ...extras];
    }
    return typeof where === "object" ? where.models : [];
  });

  /**
   * The model the session opens on: what was picked while it is still on
   * the list, else the agent's default. Switching agents therefore drops a
   * pick made for the other one, because a Claude model id means nothing
   * to Codex.
   */
  const model = createMemo<ModelChoice | null>(() => {
    const list = models();
    if (list.length === 0) {
      return null;
    }
    const picked = modelChoice();
    return picked !== null && optionOf(list, picked) !== undefined ? picked : defaultChoice(list);
  });

  /** The catalog entry the compute chip is showing. */
  const chosen = createMemo<MachineCatalogEntry | undefined>(() => {
    const key = chosenKey();
    if (key === null) {
      return automatic()?.entry;
    }
    return entries().find((entry) => entryKey(entry) === key);
  });

  /**
   * The sentence a license-bound machine has to state before it can be
   * started, from the entry the chip is showing.
   */
  const licenseNotice = createMemo(() => {
    const entry = chosen();
    return entry === undefined ? null : billingMinimumSentence(entry);
  });

  /** What stops this session from being started, in the order to fix it. */
  const blocker = createMemo<string | null>(() => {
    if (harness() === "may" && isSecretCommand(prompt())) return "Open May → Secrets in a session";
    if (agents().length === 0) {
      return "Connect an agent first";
    }
    const where = resolved();
    if (where === "missing") {
      return "The linked model account is gone — pick another";
    }
    if (where === "none") {
      return `Link a model account for ${HARNESS_LABEL[harness()]}`;
    }
    if (where === "native" && nativeAccount() === undefined) {
      return `Connect ${HARNESS_LABEL[harness()]} natively, or pick a model account`;
    }
    if (readiness.compute().length === 0) {
      return "Add compute first";
    }
    if (
      chosenKey() !== null &&
      !readiness
        .compute()
        .some(
          (account) => account.id === chosen()?.account && account.kind === chosen()?.provider,
        )
    ) {
      return "Choose an available machine";
    }
    if (repos().length === 0) {
      return "Pick a repository first";
    }
    const limited = rateLimitedWait();
    if (limited !== null) {
      return limited;
    }
    if (resumePicking() && resume() === null) {
      return "Pick the session to resume first";
    }
    if (prompt().trim() === "" && resume() === null) {
      return "Describe a task first";
    }
    return null;
  });

  /**
   * A deliberate agent change: the effective account — implicit or
   * explicit — keeps its place while it can drive the new agent; one
   * that cannot resets to the automatic rule, explicit native included,
   * since Pi and May carry no native login.
   */
  function chooseHarness(next: HarnessKind): void {
    if (next === harness()) {
      return;
    }
    if (next !== "may") {
      setResume(null);
      setResumePicking(false);
    }
    const where = resolved();
    setHarnessChoice(next);
    if (typeof where === "object") {
      if (where.harnesses.some((kind) => kind === next)) {
        // Same account drives the new agent — the picked model and its
        // effort ride along.
        setSource(where.id);
      } else {
        setSource(undefined);
        setModelChoice(null);
      }
      return;
    }
    if (where === "native") {
      const supportsNative = readiness
        .harness()
        .some((account) => account.harness === next);
      if (!supportsNative) {
        setSource(undefined);
      }
      setModelChoice(null);
    }
  }

  /** Toggles a repository in or out of the selection, keeping pick order. */
  function toggleRepo(slug: string): void {
    const picked = repos();
    if (picked.some((entry) => entry.repo === slug)) {
      setRepos(picked.filter((entry) => entry.repo !== slug));
      return;
    }
    // No branch: the new repository's default takes it. Carrying `dev`
    // across to a repository that has no `dev` would fail the clone minutes
    // later, on a machine, with a git error.
    setRepos([...picked, { repo: slug }]);
    rememberRepo(slug);
  }

  /** Moves a picked repository to the front, making it the primary one. */
  function makePrimary(slug: string): void {
    setRepos((picked) => {
      const entry = picked.find((candidate) => candidate.repo === slug);
      return entry === undefined
        ? picked
        : [entry, ...picked.filter((candidate) => candidate.repo !== slug)];
    });
  }

  /** Pins a branch on one picked repository; `undefined` restores its default. */
  function setRepoBranch(slug: string, branch: string | undefined): void {
    setRepos((picked) =>
      picked.map((entry) =>
        entry.repo === slug
          ? { repo: entry.repo, ...(branch === undefined ? {} : { branch }) }
          : entry,
      ),
    );
  }

  /** Remembered, because it is a default for the next session too. */
  function chooseSpot(next: boolean): void {
    setSpot(next);
    setSpotPreference(next);
  }

  async function send(): Promise<void> {
    const picked = repos();
    if (sending() || blocker() !== null || picked.length === 0) {
      return;
    }
    setSending(true);
    setError(null);
    try {
      // Snapshot once: a readiness refresh mid-send must not change who
      // the session is being bound to.
      const where = resolved();
      const entry = chosen();
      const account = entry?.account;
      const chosenModel = model();
      // A native pick on a model only the projected catalog knows is a
      // gateway pick in disguise — the session bills the subscription.
      const billing =
        where === "native" &&
        chosenModel !== null &&
        !(nativeAccount()?.models ?? []).some((model) => model.id === chosenModel.model)
          ? projected()
          : where;
      const payload = resume();
      await props.onSend({
        prompt: payload === null ? prompt().trim() : "",
        ...(payload === null ? {} : { mayResume: payload }),
        repos: picked,
        ...(chosenModel === null ? {} : { model: chosenModel }),
        harness: harness(),
        ...(typeof billing === "object" ? { modelAccountId: billing.id } : {}),
        budgetLimitDollars: budget(),
        // An explicit machine is only sent when the user picked one: that
        // is what makes the session's `machine_origin` say `user`.
        ...(chosenKey() !== null && entry !== undefined && account !== null && account !== undefined
          ? {
              machine: {
                providerAccount: account,
                machineType: entry.machine_type,
                runtime: runtimeOf(entry),
                region: entry.region,
                spot: spot(),
              },
            }
          : { spot: spot() }),
      });
      setResume(null);
      // A resume never carried the draft — it stays in the box.
      if (payload === null && prompt().trim() !== "") {
        setPrompt("");
      }
    } catch (failure) {
      setError(failure);
      if (failure instanceof ApiProblem && failure.retryAfterMs !== undefined) {
        const seconds = Math.max(1, Math.ceil(failure.retryAfterMs / 1000));
        setRateLimitedWait(`Rate limited — retry in ${seconds}s`);
        clearTimeout(rateLimitTimer);
        rateLimitTimer = setTimeout(() => setRateLimitedWait(null), failure.retryAfterMs);
      }
    } finally {
      setSending(false);
    }
  }

  return (
    <ComposerShell
      may={harness() === "may"}
      value={prompt()}
      onInput={setPrompt}
      onSubmit={() => void send()}
      placeholder="Describe a task"
      label="Describe a task"
      disabled={sending() || resumePicking()}
      controls={
        <>
          <HarnessChip harness={harness()} agents={agents()} onChoose={chooseHarness} />
          <SourceChip
            harness={harness()}
            where={resolved()}
            native={nativeAccount()}
            compatible={compatibleAccounts()}
            onChoose={(picked) => {
              const where = resolved();
              const same =
                picked === null
                  ? where === "native"
                  : picked === undefined
                    ? where !== "missing"
                    : typeof where === "object" && where.id === picked;
              setSource(picked);
              if (!same) {
                setModelChoice(null);
              }
            }}
          />
        </>
      }
      trailing={
        <Show when={model()}>
          {(choice) => (
            <ModelChip models={models()} choice={choice()} align="end" onChoose={setModelChoice} />
          )}
        </Show>
      }
      action={
        <button
          type="button"
          class={styles.send}
          disabled={blocker() !== null || sending()}
          title={blocker() ?? (resume() === null ? "Start session" : "Resume May session")}
          aria-label={blocker() ?? (resume() === null ? "Start session" : "Resume May session")}
          onClick={() => void send()}
        >
          <ArrowUp size={16} aria-hidden="true" />
        </button>
      }
      tray={
        <>
          <div class={styles.trayStart}>
            <RepoChip
              repos={repos()}
              onToggle={toggleRepo}
              onPrimary={makePrimary}
              onBranch={setRepoBranch}
            />
          </div>
          <div class={styles.trayEnd}>
            <ComputeChip
              linked={readiness.compute().length > 0}
              accounts={readiness.compute()}
              automatic={automatic()}
              entry={chosen()}
              catalog={entries()}
              error={machineError()}
              pending={pending()}
              pendingShort={pendingShort()}
              catalogTimedOut={catalogTimedOut()}
              onRetryCatalog={retryCatalog}
              chosenKey={chosenKey()}
              spot={spot()}
              onChoose={setChosenKey}
              onSpot={chooseSpot}
            />
            <BudgetChip dollars={budget()} onChange={setBudget} />
          </div>
        </>
      }
    >
      <Show when={harness() === "may"}>
        <MayResume onPrepared={setResume} onActive={setResumePicking} />
      </Show>
      <Show when={licenseNotice()}>
        {(sentence) => (
          <p class={styles.licence}>
            <AlertTriangle size={14} aria-hidden="true" />
            {sentence()}
          </p>
        )}
      </Show>
      <ProblemNotice error={error()} />
    </ComposerShell>
  );
}

/**
 * Which agent will drive the session, or the way to link one.
 *
 * The rows are the agents any credential makes possible — native accounts
 * and model accounts alike — so Pi and May appear the moment an account
 * can drive them, without an account row to fake a native one. The
 * connect flow is the list's last row: a readout that leaves the page
 * when clicked is not a chip, it is a link wearing one.
 */
function HarnessChip(props: {
  harness: HarnessKind;
  agents: HarnessKind[];
  onChoose: (harness: HarnessKind) => void;
}) {
  return (
    <Show
      when={props.agents.length > 0}
      fallback={
        <A href="/connect/harness" class={cx(styles.chip, styles.chipMissing)}>
          <Plus size={13} aria-hidden="true" />
          Connect an agent
        </A>
      }
    >
      <Popover
        label="Agent"
        trigger={(attrs) => (
          <button
            id={attrs.id}
            onClick={attrs.onClick}
            aria-expanded={attrs.expanded()}
            aria-haspopup="dialog"
            type="button"
            class={styles.chip}
          >
            <Logomark mark={HARNESS_MARK[props.harness]} size={13} />
            <span class={styles.chipLabel}>{HARNESS_LABEL[props.harness]}</span>
          </button>
        )}
      >
        {(close) => (
          <div class={styles.popover}>
            <ul class={styles.optionsFill}>
              <For each={props.agents}>
                {(agent) => (
                  <li>
                    <button
                      type="button"
                      class={cx(
                        styles.option,
                        agent === props.harness && styles.optionChosen,
                      )}
                      onClick={() => {
                        props.onChoose(agent);
                        close();
                      }}
                    >
                      <Logomark mark={HARNESS_MARK[agent]} size={13} />
                      {HARNESS_LABEL[agent]}
                      <Show when={agent === props.harness}>
                        <Check size={13} aria-hidden="true" />
                      </Show>
                    </button>
                  </li>
                )}
              </For>
            </ul>
            <A href="/connect/harness" class={styles.option}>
              <Plus size={13} aria-hidden="true" />
              Connect another agent
            </A>
          </div>
        )}
      </Popover>
    </Show>
  );
}

/**
 * Where the agent's credential comes from — native, or a model account.
 *
 * One compact chip beside the agent: its label is the account's vendor
 * when a subscription is bound, `ChatGPT` when the native credential is a
 * ChatGPT grant projected over the agent, and `Agent account` for a
 * credential of the agent's own. The popover rows are native (only when
 * the agent is linked), then every compatible subscription. A gateway
 * agent has no native row at all — there is nothing native to point at.
 */
function SourceChip(props: {
  harness: HarnessKind;
  where: ModelAccountView | "native" | "missing" | "none";
  native: HarnessAccountView | undefined;
  compatible: ModelAccountView[];
  onChoose: (source: string | null | undefined) => void;
}) {
  const nativeLabel = () =>
    props.native?.model_account_id != null ? "ChatGPT" : "Agent account";
  const label = () => {
    const where = props.where;
    if (where === "native") {
      return nativeLabel();
    }
    if (where === "missing" || where === "none") {
      return "Model account";
    }
    return MODEL_PRODUCT[where.provider];
  };
  return (
    <Popover
      label="Model account"
      trigger={(attrs) => (
        <button
          id={attrs.id}
          onClick={attrs.onClick}
          aria-expanded={attrs.expanded()}
          aria-haspopup="dialog"
          type="button"
          class={styles.chip}
        >
          <span class={styles.chipLabel}>{label()}</span>
        </button>
      )}
    >
      {(close) => (
        <div class={styles.popover}>
          <ul class={styles.optionsFill}>
            <Show when={props.native !== undefined}>
              <li>
                <button
                  type="button"
                  class={cx(
                    styles.option,
                    props.where === "native" && styles.optionChosen,
                  )}
                  onClick={() => {
                    props.onChoose(null);
                    close();
                  }}
                >
                  <Logomark mark={HARNESS_MARK[props.harness]} size={13} />
                  <span>{nativeLabel()}</span>
                  <span class={styles.optionMeta}>{props.native?.label}</span>
                  <Show when={props.where === "native"}>
                    <Check size={13} aria-hidden="true" />
                  </Show>
                </button>
              </li>
            </Show>
            <For each={props.compatible}>
              {(account) => (
                <li>
                  <button
                    type="button"
                    class={cx(
                      styles.option,
                      typeof props.where === "object" &&
                        props.where.id === account.id &&
                        styles.optionChosen,
                    )}
                    onClick={() => {
                      props.onChoose(account.id);
                      close();
                    }}
                  >
                    <span>{MODEL_PRODUCT[account.provider]}</span>
                    <span class={styles.optionMeta}>{account.label}</span>
                    <Show
                      when={
                        typeof props.where === "object" &&
                        props.where.id === account.id
                      }
                    >
                      <Check size={13} aria-hidden="true" />
                    </Show>
                  </button>
                </li>
              )}
            </For>
          </ul>
          <A href="/connect/models" class={styles.option}>
            <Plus size={13} aria-hidden="true" />
            Link a model account
          </A>
        </div>
      )}
    </Popover>
  );
}

/**
 * The machine flyco will actually use — not a dropdown of the catalog.
 *
 * The chip shows the answer `GET /v1/machines/default` gives, and the
 * popover is where that answer can be overridden. Picking a type here is
 * what makes the session's machine "chosen by you", which a later issue
 * uses to keep the agent from resizing out from under the user.
 */
function ComputeChip(props: {
  linked: boolean;
  accounts: ProviderAccountView[];
  automatic: MachineDefault | undefined;
  entry: MachineCatalogEntry | undefined;
  catalog: MachineCatalogEntry[];
  /** Why the catalog or the automatic pick is missing, when either failed. */
  error: unknown;
  /**
   * What flyco is still reading, when it is still reading something.
   *
   * The chip and the picker both say it. Until an account has been read it
   * offers no machine, no region and no architecture, and a picker that
   * showed empty selects and "this account offers no machine anywhere"
   * would be stating a fact nobody has established yet.
   */
  pending: string | null;
  /** The same wait as `pending`, sized for the chip. */
  pendingShort: string | null;
  catalogTimedOut: boolean;
  onRetryCatalog: () => void;
  chosenKey: string | null;
  spot: boolean;
  onChoose: (key: string | null) => void;
  onSpot: (spot: boolean) => void;
}) {
  const sizeText = createMemo(() => {
    const entry = props.entry;
    if (entry === undefined) {
      return null;
    }
    return capacityLabel(entry) ?? entryChipName(entry);
  });

  /** The sentence a license-bound machine has to show before send. */
  const warning = createMemo(() =>
    props.entry === undefined ? null : billingMinimumSentence(props.entry),
  );

  return (
    <Show
      when={props.linked}
      fallback={
        <A href="/connect/compute" class={cx(styles.chip, styles.chipMissing)}>
          <Plus size={13} aria-hidden="true" />
          Add compute
        </A>
      }
    >
      <Popover
        label="Compute"
        align="end"
        panelClass={styles.popoverWide}
        anchorClass={styles.anchorShrink}
        trigger={(attrs) => (
          <button
            id={attrs.id}
            onClick={attrs.onClick}
            aria-expanded={attrs.expanded()}
            aria-haspopup="dialog"
            type="button"
            class={cx(styles.chip, styles.chipShrink, warning() !== null && styles.chipBound)}
          >
            <Show
              when={props.entry !== undefined && PROVIDER_MARK[props.entry.provider]}
              fallback={<Server size={13} aria-hidden="true" />}
            >
              {(mark) => <Logomark mark={mark()} size={13} />}
            </Show>
            <span class={styles.chipLabel}>
              {sizeText() ?? props.pendingShort ?? "Choosing\u2026"}
            </span>
          </button>
        )}
      >
        {() => (
          <MachinePicker
            catalog={props.catalog}
            accounts={props.accounts}
            automatic={props.automatic}
            spot={props.spot}
            chosenKey={props.chosenKey}
            onChoose={props.onChoose}
            onSpot={props.onSpot}
            error={props.error}
            pending={props.pending ?? undefined}
            codespaceHint
          >
            <Show when={props.catalogTimedOut}>
              <button type="button" class={styles.option} onClick={props.onRetryCatalog}>
                Retry
              </button>
            </Show>
          </MachinePicker>
        )}
      </Popover>
    </Show>
  );
}

/**
 * Which repositories the agent works across.
 *
 * Multi-select rather than the single choice it was: a session can work
 * over several checkouts, so every repository row is a toggle and the
 * popover keeps the picked set on top, in the order they were picked — the
 * first is the session's primary repository, the one its header names.
 * Each picked row carries its own branch picker, because a branch is a
 * fact about one repository and a session of three needs three answers.
 *
 * Picking stays open rather than closing on each click: choosing three
 * repositories through a popover that shut after each would be three trips
 * through the same search.
 */
function RepoChip(props: {
  repos: NewSessionRepo[];
  onToggle: (slug: string) => void;
  onPrimary: (slug: string) => void;
  onBranch: (slug: string, branch: string | undefined) => void;
}) {
  const [opened, setOpened] = createSignal(false);
  const [query, setQuery] = createSignal("");
  const [debouncedQuery, setDebouncedQuery] = createSignal("");

  createEffect(() => {
    const next = query();
    if (next === debouncedQuery()) {
      return;
    }
    const timer = setTimeout(() => setDebouncedQuery(next), 250);
    onCleanup(() => clearTimeout(timer));
  });

  const [results] = createQuery(
    () => (opened() ? debouncedQuery() : undefined),
    (needle: string) => listRepos(needle),
  );
  const recents = createMemo(() => recentRepos().slice(0, MAX_RECENT_REPOS));

  /** The picked slugs, for the check each listed row carries. */
  const picked = createMemo(() => new Set(props.repos.map((entry) => entry.repo)));

  /**
   * The rest of the account's repositories.
   *
   * While the search box is empty the recents are already listed above, and
   * repeating them under a second heading would make the popover look like
   * it had failed to notice.
   */
  const rest = createMemo(() => {
    const listed = new Set(query().trim() === "" ? recents() : []);
    return (results() ?? []).filter((candidate) => !listed.has(candidate.slug));
  });

  /** `flyco`, `flyco +2`, or the ask. */
  const label = createMemo(() => {
    const [first] = props.repos;
    if (first === undefined) {
      return "Select repositories";
    }
    const extra = props.repos.length - 1;
    return extra === 0 ? first.repo : `${first.repo} +${extra}`;
  });

  return (
    <Popover
      label="Repositories"
      panelClass={styles.popoverWide}
      trigger={(attrs) => (
        <button
          id={attrs.id}
          onClick={() => {
            setOpened(true);
            attrs.onClick();
          }}
          aria-expanded={attrs.expanded()}
          aria-haspopup="dialog"
          type="button"
          class={cx(styles.chip, props.repos.length === 0 && styles.chipMissing)}
        >
          <FolderGit2 size={13} aria-hidden="true" />
          <span class={styles.chipLabel}>{label()}</span>
        </button>
      )}
    >
      {() => (
        <div class={styles.popover}>
          <Show when={props.repos.length > 0}>
            <ul class={styles.options}>
              <For each={props.repos}>
                {(entry, index) => (
                  <li class={styles.pickedRow}>
                    <span class={styles.pickedSlug} title={entry.repo}>
                      {entry.repo}
                    </span>
                    <RepoBranchPicker
                      slug={entry.repo}
                      branch={entry.branch ?? null}
                      onChoose={(branch) => props.onBranch(entry.repo, branch)}
                    />
                    <Show when={index() > 0}>
                      <button
                        type="button"
                        class={styles.pickedAction}
                        title="Make primary"
                        aria-label={`Make ${entry.repo} the primary repository`}
                        onClick={() => props.onPrimary(entry.repo)}
                      >
                        <ArrowUpToLine size={13} aria-hidden="true" />
                      </button>
                    </Show>
                    <button
                      type="button"
                      class={styles.pickedAction}
                      title="Remove"
                      aria-label={`Remove ${entry.repo}`}
                      onClick={() => props.onToggle(entry.repo)}
                    >
                      <X size={13} aria-hidden="true" />
                    </button>
                  </li>
                )}
              </For>
            </ul>
          </Show>
          <SearchField
            placeholder="Search your repositories"
            aria-label="Search your repositories"
            value={query()}
            onInput={(event) => setQuery(event.currentTarget.value)}
          />
          <Show when={query().trim() === "" && recents().length > 0}>
            <p class={styles.popoverTitle}>Recent</p>
            <ul class={styles.options}>
              <For each={recents()}>
                {(slug) => (
                  <RepoRow
                    slug={slug}
                    picked={picked().has(slug)}
                    onToggle={props.onToggle}
                  />
                )}
              </For>
            </ul>
          </Show>
          <Show when={rest().length > 0}>
            <p class={styles.popoverTitle}>Your repositories</p>
            <ul class={styles.optionsFill}>
              <For each={rest()}>
                {(candidate: RepoSummary) => (
                  <RepoRow
                    slug={candidate.slug}
                    picked={picked().has(candidate.slug)}
                    isPrivate={candidate.private}
                    onToggle={props.onToggle}
                  />
                )}
              </For>
            </ul>
          </Show>
          <ProblemNotice error={results.error} action={reconnectGithub(results.error)} />
        </div>
      )}
    </Popover>
  );
}

/** One repository row in the picker: a toggle, checked when picked. */
function RepoRow(props: {
  slug: string;
  picked: boolean;
  isPrivate?: boolean;
  onToggle: (slug: string) => void;
}) {
  return (
    <li>
      <button
        type="button"
        role="checkbox"
        aria-checked={props.picked}
        class={cx(styles.option, props.picked && styles.optionChosen)}
        onClick={() => props.onToggle(props.slug)}
      >
        {props.slug}
        <Show when={props.isPrivate === true}>
          <span class={styles.optionMeta}>private</span>
        </Show>
        <Show when={props.picked}>
          <Check size={13} aria-hidden="true" class={cx(styles.pickedCheck)} />
        </Show>
      </button>
    </li>
  );
}

/** What the session may spend on compute before flyco stops it. */
function BudgetChip(props: { dollars: number; onChange: (dollars: number) => void }) {
  return (
    <BudgetPicker
      dollars={props.dollars}
      onChange={props.onChange}
      align="end"
      trigger={(attrs) => (
        <button
          id={attrs.id}
          onClick={attrs.onClick}
          aria-expanded={attrs.expanded()}
          aria-haspopup="dialog"
          type="button"
          class={styles.chip}
        >
          <Wallet size={13} aria-hidden="true" />
          <span class={styles.chipLabel}>${props.dollars}</span>
        </button>
      )}
    />
  );
}
