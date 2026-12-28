/**
 * Session creation, on top of the typed client.
 */
import {
  completeMayHandoff,
  createSession,
  type HarnessKind,
  type ModelChoice,
  type Runtime,
  type SessionDetail,
} from "./client";
import { dollarsToUsdMicros } from "../lib/money";

/**
 * One repository a session is asked to work in, as the repository chip
 * records it. Order matters: the first is the session's primary
 * repository — the one the header names.
 */
export interface NewSessionRepo {
  repo: string;
  /**
   * Branch to work on. Omitted, the control plane records the repository's
   * default branch, so a session always names the branch each checkout is
   * on.
   */
  branch?: string;
}

/**
 * A local May conversation prepared for resume: the source's own session
 * name and its portable dump — the database itself never rides the wire.
 */
export interface MayResumePayload {
  sourceId: string;
  transcript: Blob;
}

/** The control plane's transcript ceiling — `core/src/handoff.rs`'s own. */
export const MAY_TRANSCRIPT_BYTES_MAX = 1024 * 1024 * 1024;

export interface NewSessionInput {
  /**
   * What the agent should do first.
   *
   * Required, and the only thing the user has to type: it becomes the
   * session's first user message and its title. The user types once.
   */
  prompt: string;
  /**
   * The repositories the session works across, first is primary. Never
   * empty — a session with no repository has no workspace to work in.
   */
  repos: NewSessionRepo[];
  harness: HarnessKind;
  /**
   * The model the agent runs, and at what effort. Omitted, the session
   * opens on the harness's own default.
   */
  model?: ModelChoice;
  /**
   * The model subscription the session runs on — its id only. Omitted,
   * the session runs natively on the linked harness account; a gateway
   * agent (Pi, May) has no native account, so omitting it there is a
   * request the control plane refuses.
   */
  modelAccountId?: string;
  /** Whole-dollar budget limit, as the budget chip sets it. */
  budgetLimitDollars: number;
  /**
   * The machine to provision on. Omitted, flyco picks the cheapest
   * deployable Linux type from the caller's catalog that clears its size
   * floor, and records the session's machine as automatically chosen.
   */
  machine?: {
    providerAccount: string;
    machineType: string;
    /**
     * Whether that type is a virtual machine or a managed container, as the
     * catalog entry it came from says. Sent because the control plane
     * checks it: a request whose runtime disagrees with the type it names
     * is a picker working from a catalog that has since changed, and it is
     * refused rather than provisioned as whatever is on offer.
     */
    runtime: Runtime;
    region: string;
    spot: boolean;
    diskGib?: number;
  };
  /**
   * Spot preference when flyco picks the machine. Ignored when `machine`
   * names a type.
   */
  spot?: boolean;
  /**
   * A local May session to resume — history only: the request then needs
   * a `may` harness, a bound model account and an empty prompt, and the
   * dump uploads before provisioning starts.
   */
  mayResume?: MayResumePayload;
}

export async function requestNewSession(input: NewSessionInput): Promise<SessionDetail> {
  const resume = input.mayResume;
  if (resume !== undefined) {
    if (input.harness !== "may") {
      throw new Error("a May resume only runs on the `may` harness");
    }
    if (input.modelAccountId === undefined) {
      throw new Error("a May resume needs the model account it bills to");
    }
    if (input.prompt.trim() !== "") {
      throw new Error("a May resume carries no prompt");
    }
    // Refused before create so an oversize dump never parks a
    // provisioned session.
    if (resume.transcript.size > MAY_TRANSCRIPT_BYTES_MAX) {
      throw new Error("the local May transcript is over the handoff ceiling");
    }
  }
  const created = await createSession({
    prompt: input.prompt,
    // A branch is sent only when the user picked one: omitted, the control
    // plane reads each repository's default from GitHub and records *that*,
    // so the branch a session is on is never this browser's guess.
    repos: input.repos.map(({ repo, branch }) =>
      branch === undefined ? { repo } : { repo, branch },
    ),
    harness: input.harness,
    ...(input.model === undefined ? {} : { model: input.model }),
    // Sent only for a bound session — a null here is read as "native",
    // and the input already knows: the key is absent unless the composer
    // bound the session to an account.
    ...(input.modelAccountId === undefined
      ? {}
      : { model_account_id: input.modelAccountId }),
    budget_limit: dollarsToUsdMicros(input.budgetLimitDollars),
    ...(input.machine === undefined
      ? { spot: input.spot ?? true }
      : {
          machine: {
            provider_account: input.machine.providerAccount,
            machine_type: input.machine.machineType,
            runtime: input.machine.runtime,
            region: input.machine.region,
            spot: input.machine.spot,
            ...(input.machine.diskGib === undefined
              ? {}
              : { disk_gib: input.machine.diskGib }),
          },
        }),
    ...(resume === undefined
      ? {}
      : {
          source: {
            kind: "local_handoff" as const,
            harness: "may" as const,
            session_id: resume.sourceId,
            base_commit: "",
            local_workdir: "",
          },
        }),
  });
  if (resume !== undefined) {
    // PUT cleanup is completeMayHandoff's own: a manifest outcome —
    // landed or not — is never undone from this side.
    await completeMayHandoff(created.id, resume.transcript);
  }
  return created;
}
