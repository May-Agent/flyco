/**
 * The first-run sequence, as data (docs/ux.md §4).
 *
 * The pages are a list computed from the answers so far rather than a tree
 * of components nested inside one another: choosing Azure appends Azure's
 * pages, answering the student question appends a credit page only when a
 * programme matched, and a pasted Azure block with no subscription in it
 * appends the one page that asks for it. `Back` goes one page back and
 * keeps every answer, so a page that is returned to shows what it showed
 * when it was left.
 *
 * Nothing here renders or fetches. The frame (`components/flow/Flow.tsx`)
 * holds one `FlowState`, asks this module which page is current and how far
 * along each stage is, and hands the page component `advance` — which is
 * how every answer gets in.
 */
import type {
  ClaudeOauthStart,
  CloudProviderKind,
  DevinOauthStart,
  HarnessAccountView,
  HarnessKind,
  ModelAccountView,
  ModelProvider,
  ProviderBonusHint,
  ProviderOauthChoice,
} from "../api/client";
import type { AzureServicePrincipal } from "./azureCredentials";

/** The stages a connection flow can walk; a settings-launched flow covers one. */
export type Stage = "meet" | "agent" | "model" | "compute";

/** How an agent is being linked, until it is. */
export type AgentRoute =
  /**
   * The vendor's own sign-in: Anthropic's code, OpenAI's device flow, or
   * Devin's code.
   */
  | "sign-in"
  /** The one-field page behind *Use an API key instead*. */
  | "api-key";

/** How a cloud with a consent screen is being linked. */
export type CloudRoute = "sign-in" | "cloud-shell";

/**
 * The clouds whose own sign-in flyco can hand a link to.
 *
 * Codespaces signs in with GitHub — the same vendor flyco itself signs in
 * with — asking for the `codespace` scope the account's own sign-in did
 * not need. Unlike the other two there is nothing to choose afterwards:
 * the environment repository is created control-plane side at finish.
 */
export type ConsentCloud = "azure" | "gcp" | "codespaces";

/** What a vendor's consent screen handed back. */
export interface CloudConsent {
  readonly attemptId: string;
  /** Who signed in, as the vendor names them. */
  readonly account: string;
  /** What that account may link: subscriptions, or projects. */
  readonly choices: readonly ProviderOauthChoice[];
}

/** The accounts linked, by agent: before the flow opened, or during it. */
export type LinkedAgents = Readonly<
  Partial<Record<HarnessKind, HarnessAccountView>>
>;

/**
 * The model subscriptions linked, by vendor: before the flow opened, or
 * during it.
 */
export type LinkedModels = Readonly<
  Partial<Record<ModelProvider, ModelAccountView>>
>;

/** Every answer the flow collects, in the order the pages ask for them. */
export interface FlowAnswers {
  /**
   * What is linked. The agent is never chosen here — a task chooses its
   * agent in the composer — so stage B is one page listing every agent
   * with its status, and an agent's sign-in pages follow it only while
   * that agent is the one being linked.
   */
  readonly agents: LinkedAgents;
  /** The agent chosen on the list, whose sign-in pages follow it. */
  readonly linking: NativeHarness | null;
  /**
   * What is linked. A model subscription is harness-independent, so it is
   * keyed by vendor rather than agent.
   */
  readonly models: LinkedModels;
  /** The model vendor chosen on the list, whose sign-in page follows it. */
  readonly linkingModel: ModelProvider | null;
  /** How each agent is being linked, until it is. */
  readonly routes: Readonly<Record<NativeHarness, AgentRoute>>;
  /**
   * The Claude sign-in that was opened, which the paste page redeems
   * against; the paste page exists only while there is one.
   */
  readonly claudeAttempt: ClaudeOauthStart | null;
  /**
   * The Devin sign-in that was opened, which the paste page redeems
   * against; the paste page exists only while there is one.
   */
  readonly devinAttempt: DevinOauthStart | null;
  readonly compute: CloudProviderKind | null;
  /**
   * How Azure or Google Cloud is being linked: the vendor's own consent
   * screen, which is the road, or their terminal in the browser, which is
   * the quiet link for a tenant that blocks consent.
   */
  readonly cloudRoute: CloudRoute;
  /**
   * The consent that came back: who signed in and what they may link. The
   * choice page exists only while there is one.
   */
  readonly cloudConsent: CloudConsent | null;
  /** The subscription or project chosen from that consent. */
  readonly cloudChoice: string | null;
  readonly newToProvider: boolean | null;
  readonly student: boolean | null;
  /** What `POST /v1/providers/quickstart` matched, for every provider it named. */
  readonly programmes: readonly ProviderBonusHint[];
  /** The pasted Azure block, as pasted, so the page shows it again on `Back`. */
  readonly azurePaste: string;
  /** The service principal read out of that block. */
  readonly azurePrincipal: AzureServicePrincipal | null;
  /** The subscription typed in when the pasted block carried none. */
  readonly azureSubscription: string | null;
}

/** A flow that has asked nothing yet. */
export const NO_ANSWERS: FlowAnswers = {
  agents: {},
  linking: null,
  models: {},
  linkingModel: null,
  routes: {
    claude_code: "sign-in",
    codex: "sign-in",
    devin: "sign-in",
    antigravity: "api-key",
  },
  claudeAttempt: null,
  devinAttempt: null,
  compute: null,
  cloudRoute: "sign-in",
  cloudConsent: null,
  cloudChoice: null,
  newToProvider: null,
  student: null,
  programmes: [],
  azurePaste: "",
  azurePrincipal: null,
  azureSubscription: null,
};

/** The accounts a readiness read found, keyed by agent, for `FlowAnswers.agents`. */
export function linkedAgents(
  accounts: readonly HarnessAccountView[],
): LinkedAgents {
  return Object.fromEntries(
    accounts.map((account) => [account.harness, account]),
  );
}

/** The model subscriptions a model flow can link, keyed by vendor. */
export function linkedModels(
  accounts: readonly ModelAccountView[],
): LinkedModels {
  return Object.fromEntries(
    accounts.map((account) => [account.provider, account]),
  );
}

/**
 * The agents flyco links natively, in the order the agent stage links them.
 *
 * Pi and May are harnesses but never take a native credential — they run
 * only through a model account — so they are deliberately not here, and
 * every sign-in map narrows to this tuple.
 */
export const EVERY_AGENT = [
  "claude_code",
  "codex",
  "devin",
  "antigravity",
] as const satisfies readonly HarnessKind[];

/** A harness that takes a native credential — exactly {@link EVERY_AGENT}. */
export type NativeHarness = (typeof EVERY_AGENT)[number];

/** The model vendors flyco links, in the order the model stage offers them. */
export const EVERY_MODEL_PROVIDER: readonly ModelProvider[] = ["openai", "xai"];

/** Which stages this flow walks, where it is, and what it has been told. */
export interface FlowState {
  readonly stages: readonly Stage[];
  /**
   * Which agents the agent stage links, in order: every one on `/welcome`,
   * the one a settings card named when opened from there.
   */
  readonly agents: readonly NativeHarness[];
  /** Which model vendors the model stage links, in order. */
  readonly models: readonly ModelProvider[];
  /** Index into `pagesFor(state)`. */
  readonly position: number;
  readonly answers: FlowAnswers;
}

/** The cloud providers, which are every compute kind but a machine the user owns. */
export type CloudKind = Exclude<CloudProviderKind, "host">;

/** One page of the sequence, with whatever it needs beyond the answers. */
export type Page =
  | { readonly id: "meet" }
  | { readonly id: "agents" }
  | { readonly id: "models" }
  | {
      readonly id: "model-sign-in";
      readonly provider: ModelProvider;
      /**
       * The agent this sign-in is linking, when it stands in for one.
       *
       * `ChatGPT` is Codex's sign-in — the one link covers the native
       * driver and the gateways — so the codex agent's `sign-in` route is
       * this page, not a flow of its own. Codex is the only agent whose
       * sign-in a model flow stands in for.
       */
      readonly agent?: "codex";
    }
  | { readonly id: "claude-sign-in" }
  | { readonly id: "claude-paste" }
  | { readonly id: "devin-sign-in" }
  | { readonly id: "devin-paste" }
  | { readonly id: "api-key"; readonly agent: NativeHarness }
  | { readonly id: "compute-choice" }
  | { readonly id: "new-to-provider"; readonly provider: CloudKind }
  | { readonly id: "student"; readonly provider: CloudKind }
  | {
      readonly id: "credit";
      readonly provider: CloudKind;
      readonly programmes: readonly ProviderBonusHint[];
    }
  | { readonly id: "cloud-sign-in"; readonly provider: ConsentCloud }
  | { readonly id: "cloud-choice"; readonly provider: ConsentCloud }
  | { readonly id: "azure-command" }
  | { readonly id: "azure-paste" }
  | { readonly id: "azure-subscription" }
  | { readonly id: "aws-policy" }
  | { readonly id: "aws-keys" }
  | { readonly id: "gcp-commands" }
  | { readonly id: "gcp-key-file" }
  | { readonly id: "host-enroll" };

export type PageId = Page["id"];

/** The stage a page belongs to. */
export function stageOf(page: Page): Stage {
  switch (page.id) {
    case "meet":
      return "meet";
    case "agents":
    case "claude-sign-in":
    case "claude-paste":
    case "devin-sign-in":
    case "devin-paste":
    case "api-key":
      return "agent";
    case "models":
      return "model";
    case "model-sign-in":
      // A `ChatGPT` sign-in standing in for Codex is the agent stage's
      // page, not the model stage's.
      return page.agent === undefined ? "model" : "agent";
    case "compute-choice":
    case "new-to-provider":
    case "student":
    case "credit":
    case "cloud-sign-in":
    case "cloud-choice":
    case "azure-command":
    case "azure-paste":
    case "azure-subscription":
    case "aws-policy":
    case "aws-keys":
    case "gcp-commands":
    case "gcp-key-file":
    case "host-enroll":
      return "compute";
  }
}

/**
 * One agent's sign-in pages: the vendor's own sign-in, and behind it
 * whatever its route still needs — the paste page while a Claude or Devin
 * sign-in is open, the key page behind *Use an API key instead*.
 */
function agentPages(answers: FlowAnswers, agent: NativeHarness): Page[] {
  if (agent === "antigravity") {
    return [{ id: "api-key", agent }];
  }
  const signIn: Page =
    agent === "claude_code"
      ? { id: "claude-sign-in" }
      : agent === "devin"
        ? { id: "devin-sign-in" }
        : { id: "model-sign-in", provider: "openai", agent };
  switch (answers.routes[agent]) {
    case "sign-in":
      if (agent === "claude_code" && answers.claudeAttempt !== null) {
        return [signIn, { id: "claude-paste" }];
      }
      if (agent === "devin" && answers.devinAttempt !== null) {
        return [signIn, { id: "devin-paste" }];
      }
      return [signIn];
    case "api-key":
      return [signIn, { id: "api-key", agent }];
  }
}

/**
 * Stage B's pages.
 *
 * One page lists every agent with its status, however many agents there
 * are; the sign-in pages of the one chosen there follow it until that
 * agent is linked, when `finishLink` returns to the list. A flow opened
 * for one agent by name — a settings card's `Connect` — has nothing to
 * list and walks that agent's sign-in pages alone.
 */
function agentStagePages(state: FlowState): Page[] {
  const only = state.agents.length === 1 ? state.agents[0] : undefined;
  if (only !== undefined) {
    return agentPages(state.answers, only);
  }
  const linking = state.answers.linking;
  return [
    { id: "agents" },
    ...(linking === null ? [] : agentPages(state.answers, linking)),
  ];
}

/**
 * The model stage's pages.
 *
 * One page lists both vendors with their status; the sign-in page of the
 * one chosen there follows it until that subscription is linked, when
 * `finishModelLink` returns to the list. A flow opened for one vendor by
 * name — a settings row's `Connect` — has nothing to list and walks that
 * vendor's sign-in page alone.
 */
function modelStagePages(state: FlowState): Page[] {
  const only = state.models.length === 1 ? state.models[0] : undefined;
  if (only !== undefined) {
    return [{ id: "model-sign-in", provider: only }];
  }
  const linking = state.answers.linkingModel;
  return [
    { id: "models" },
    ...(linking === null ? [] : [{ id: "model-sign-in", provider: linking } as Page]),
  ];
}

/** The programmes the quickstart matched for the chosen provider. */
export function matchingProgrammes(
  answers: FlowAnswers,
): readonly ProviderBonusHint[] {
  return answers.programmes.filter((hint) => hint.provider === answers.compute);
}

/**
 * The consent road for Azure or Google Cloud: the vendor's sign-in, then
 * the choice of what to link once the consent is back. Azure's key page
 * follows separately, because it belongs to both roads.
 *
 * Codespaces walks the sign-in alone: its finish takes no choice, and the
 * sign-in page calls it the moment GitHub sends the browser back, so a
 * `cloudConsent` is never set for it and the choice page never appears.
 */
function consentPages(answers: FlowAnswers, provider: ConsentCloud): Page[] {
  const pages: Page[] = [{ id: "cloud-sign-in", provider }];
  if (answers.cloudConsent !== null) {
    pages.push({ id: "cloud-choice", provider });
  }
  return pages;
}

/** One cloud provider's own pages, after the bonus questions. */
function providerPages(answers: FlowAnswers, provider: CloudKind): Page[] {
  switch (provider) {
    case "azure": {
      if (answers.cloudRoute === "sign-in") {
        return consentPages(answers, "azure");
      }
      const pages: Page[] = [{ id: "azure-command" }, { id: "azure-paste" }];
      // The CLI's default output names no subscription; the page that asks
      // for one exists only when the paste turned out to lack it.
      if (
        answers.azurePrincipal !== null &&
        answers.azurePrincipal.subscriptionId === null
      ) {
        pages.push({ id: "azure-subscription" });
      }
      return pages;
    }
    case "aws":
      return [{ id: "aws-policy" }, { id: "aws-keys" }];
    case "gcp":
      return answers.cloudRoute === "sign-in"
        ? consentPages(answers, "gcp")
        : [{ id: "gcp-commands" }, { id: "gcp-key-file" }];
    case "codespaces":
      return consentPages(answers, "codespaces");
  }
}

/** Stage C's pages, given what has been answered. */
function computePages(answers: FlowAnswers): Page[] {
  const pages: Page[] = [{ id: "compute-choice" }];
  const provider = answers.compute;
  if (provider === null) {
    return pages;
  }
  if (provider === "host") {
    // No bonus questions: there is no free credit for hardware somebody
    // already bought, and "new to your own machine" has no answer.
    pages.push({ id: "host-enroll" });
  } else {
    pages.push(
      { id: "new-to-provider", provider },
      { id: "student", provider },
    );
    const programmes = matchingProgrammes(answers);
    if (programmes.length > 0) {
      pages.push({ id: "credit", provider, programmes });
    }
    pages.push(...providerPages(answers, provider));
  }
  return pages;
}

function stagePages(stage: Stage, state: FlowState): Page[] {
  switch (stage) {
    case "meet":
      return [{ id: "meet" }];
    case "agent":
      return agentStagePages(state);
    case "model":
      return modelStagePages(state);
    case "compute":
      return computePages(state.answers);
  }
}

/** The pages the flow will walk, as far as the answers so far determine them. */
export function pagesFor(state: FlowState): Page[] {
  return state.stages.flatMap((stage) => stagePages(stage, state));
}

/**
 * The page on screen.
 *
 * Fast fail: a position past the end is a bug in whoever advanced — the
 * frame finishes the flow instead of advancing off its last page.
 */
export function currentPage(state: FlowState): Page {
  const page = pagesFor(state)[state.position];
  if (page === undefined) {
    throw new Error(
      `flow position ${state.position} is past its ${pagesFor(state).length} pages`,
    );
  }
  return page;
}

/** What a flow is opened with. */
export interface FlowStart {
  readonly stages: readonly Stage[];
  /** Which agents the agent stage links; every one unless a caller names one. */
  readonly agents?: readonly NativeHarness[] | undefined;
  /** Which model vendors the model stage links; every one unless a caller names one. */
  readonly models?: readonly ModelProvider[] | undefined;
  /** Answers known before the first page: above all, what is linked already. */
  readonly answers?: Partial<FlowAnswers> | undefined;
  /** Where to start, when the answers above make the first pages moot. */
  readonly position?: number | undefined;
}

/** A flow at its first page, or at `position` when a caller starts it further in. */
export function startFlow(start: FlowStart): FlowState {
  if (start.stages.length === 0) {
    throw new Error("a flow needs at least one stage");
  }
  const agents = start.agents ?? EVERY_AGENT;
  if (start.stages.includes("agent") && agents.length === 0) {
    throw new Error("an agent stage needs at least one agent to link");
  }
  const models = start.models ?? EVERY_MODEL_PROVIDER;
  if (start.stages.includes("model") && models.length === 0) {
    throw new Error("a model stage needs at least one vendor to link");
  }
  const state: FlowState = {
    stages: start.stages,
    agents,
    models,
    position: start.position ?? 0,
    answers: { ...NO_ANSWERS, ...start.answers },
  };
  // Reading the page is the check: it throws when `position` is off the list.
  currentPage(state);
  return state;
}

/**
 * Where the flow stands once `answers` are merged in.
 *
 * The page on screen is found again in the recomputed sequence, so an
 * answer that appends pages (the provider choice, the student question, a
 * paste with no subscription) lands one past the page that gave it — and
 * an answer that removes pages (a link, which collapses an agent's pages
 * to its one page; a declined agent, which drops its paste page) lands one
 * past the nearest page before it that still exists. Positions are never carried across a change in the
 * sequence, only pages are.
 */
function settle(
  state: FlowState,
  answers: Partial<FlowAnswers>,
  forward: boolean,
): FlowState {
  const next: FlowState = {
    ...state,
    answers: { ...state.answers, ...answers },
  };
  const before = pagesFor(state);
  const after = pagesFor(next);
  for (let index = state.position; index >= 0; index -= 1) {
    const page = before[index] as Page;
    const found = after.findIndex((candidate) => candidate.id === page.id);
    if (found === -1) {
      if (!forward) {
        throw new Error(
          `recording an answer removed the ${page.id} page it was given on`,
        );
      }
      continue;
    }
    return { ...next, position: forward ? found + 1 : found };
  }
  throw new Error("no page of the sequence survived the answer");
}

/** Records answers and moves one page on. */
export function advance(
  state: FlowState,
  answers: Partial<FlowAnswers> = {},
): FlowState {
  return settle(state, answers, true);
}

/**
 * Records answers without moving: for what a page has to keep even if it
 * is left by `Back` — a key it minted, above all.
 */
export function record(
  state: FlowState,
  answers: Partial<FlowAnswers>,
): FlowState {
  return settle(state, answers, false);
}

/**
 * An agent got linked: its sign-in is over and its pages go.
 *
 * The flow returns to the list the agent was chosen on, which now reads
 * `Linked` beside it. A flow with no list — one opened for this agent by
 * name — has nothing to return to and moves on, which finishes it.
 */
export function finishLink(
  state: FlowState,
  agent: NativeHarness,
  account: HarnessAccountView,
): FlowState {
  const answers: Partial<FlowAnswers> = {
    agents: { ...state.answers.agents, [agent]: account },
    linking: null,
    claudeAttempt: null,
    devinAttempt: null,
    routes: {
      ...state.answers.routes,
      [agent]: agent === "antigravity" ? "api-key" : "sign-in",
    },
  };
  const next: FlowState = {
    ...state,
    answers: { ...state.answers, ...answers },
  };
  const list = pagesFor(next).findIndex((page) => page.id === "agents");
  return list === -1
    ? settle(state, answers, true)
    : { ...next, position: list };
}

/**
 * A model subscription got linked: its sign-in is over and its page goes.
 *
 * The flow returns to the list the vendor was chosen on, which now reads
 * `Linked` beside it. A flow with no list — one opened for this vendor by
 * name — has nothing to return to and moves on, which finishes it.
 */
export function finishModelLink(
  state: FlowState,
  provider: ModelProvider,
  account: ModelAccountView,
): FlowState {
  const answers: Partial<FlowAnswers> = {
    models: { ...state.answers.models, [provider]: account },
    linkingModel: null,
  };
  const next: FlowState = {
    ...state,
    answers: { ...state.answers, ...answers },
  };
  const list = pagesFor(next).findIndex((page) => page.id === "models");
  return list === -1
    ? settle(state, answers, true)
    : { ...next, position: list };
}

/** Whether `advance` walked off the end, which is how the flow finishes. */
export function isFinished(state: FlowState): boolean {
  return state.position >= pagesFor(state).length;
}

/** One page back, answers intact. Fast fail from the first page. */
export function back(state: FlowState): FlowState {
  if (state.position === 0) {
    throw new Error("cannot go back from the first page");
  }
  return { ...state, position: state.position - 1 };
}

/** How far along one stage's bar is. */
export interface StageProgress {
  readonly stage: Stage;
  /** 0 before the stage, 1 after it, and the page position inside it while on it. */
  readonly fill: number;
  readonly current: boolean;
}

/** The three bars (or however many stages this flow covers). */
export function progress(state: FlowState): StageProgress[] {
  const pages = pagesFor(state);
  const current = stageOf(currentPage(state));
  const currentIndex = state.stages.indexOf(current);
  return state.stages.map((stage, index) => {
    if (index < currentIndex) {
      return { stage, fill: 1, current: false };
    }
    if (index > currentIndex) {
      return { stage, fill: 0, current: false };
    }
    const own = pages.filter((page) => stageOf(page) === stage);
    const at = own.indexOf(pages[state.position] as Page);
    return { stage, fill: at / own.length, current: true };
  });
}
