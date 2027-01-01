/**
 * The May work surface in the PWA: jobs, tasks, repositories and swarm —
 * the four views `/jobs`, `/tasks`, `/repos`, `/swarm` open inside the
 * May chip's panel.
 *
 * Every row the user can act on carries the identity the daemon minted
 * for it — a stop or a read names that identity, never a row index, so
 * a refresh that reordered the list cannot act on the wrong row.
 */
import { For, Show, createMemo } from "solid-js";
import type { JSX } from "solid-js";
import type {
  MayBackground,
  MayBoard,
  MayClone,
  MayIssue,
  MayJobStatus,
  MayOutputTarget,
  MayPipelineStage,
  MayPr,
  MayPrDecision,
  MayStageStatus,
} from "../api/client";
import { formatDuration } from "../lib/duration";
import actions from "./MayActions.module.css";
import styles from "./MayWork.module.css";

/** The shared small-button style — `MayWork.module.css` has no own. */
const action = actions.action;

/** A job status as one readable word — `exit 0`, `killed timeout`. */
export function jobStatusLabel(status: MayJobStatus): string {
  switch (status.state) {
    case "running":
      return "running";
    case "completed":
      return `exit ${status.exit_code}`;
    case "failed":
      return "failed";
    case "killed":
      return `killed ${status.cause}`;
  }
}

/** A stage status as a word. */
export function stageStatusLabel(status: MayStageStatus): string {
  switch (status.state) {
    case "pending":
      return "pending";
    case "running":
      return "running";
    case "exited":
      return `exit ${status.exit_code}`;
  }
}

/** The props every work view shares. */
interface WorkViewProps {
  /** The label of a request in flight, if one is. */
  pending: string | undefined;
  /** Runs an action's handler — the parent's `run` gates it. */
  busy?: boolean;
}

/** A label/value row — separate facts, never joined by dots. */
function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class={styles.metric}>
      <dt>{props.label}</dt>
      <dd>{props.children}</dd>
    </div>
  );
}

/** Jobs, subagent runs and pipelines — read and stop, identity-bound. */
export function JobsView(
  props: WorkViewProps & {
    work: MayBackground | undefined;
    /** The target a read is open on, if one is. */
    outputTarget: MayOutputTarget | undefined;
    /** The identity a stop is armed for. */
    confirming: string | undefined;
    /** Arms (then fires) the stop of this row. */
    onStopJob: (pid: number, identity: string) => void;
    /** Arms (then fires) the cancel of this run. */
    onCancelRun: (runId: string, identity: string) => void;
    /** Reads a job or stage's output. */
    onRead: (target: MayOutputTarget) => void;
  },
) {
  const disabled = () => props.pending !== undefined;
  return (
    <div class={styles.list} role="list" aria-label="Background work">
      <Show when={props.work != null && total(props.work!) === 0}>
        <p class={styles.empty}>No background work.</p>
      </Show>
      <For each={props.work?.jobs ?? []}>
        {(job) => (
          <div class={styles.row} role="listitem" data-identity={job.target.identity}>
            <div class={styles.rowHead}>
              <span class={styles.pid}>pid {job.target.pid}</span>
              <span class={styles.state}>{jobStatusLabel(job.status)}</span>
              <span class={styles.dim}>{job.interpreter}</span>
              <span class={styles.dim}>{formatDuration(Math.round(job.elapsed_ms / 1000))}</span>
            </div>
            <p class={styles.script}>{job.script}</p>
            <div class={styles.rowActions}>
              <button
                type="button"
                class={action}
                disabled={disabled()}
                onClick={() => props.onRead({ kind: "job", target: job.target })}
              >
                Read
              </button>
              <Show when={job.status.state === "running"}>
                <button
                  type="button"
                  class={action}
                  disabled={disabled()}
                  onClick={() =>
                    props.onStopJob(job.target.pid, job.target.identity)
                  }
                >
                  {props.confirming === `job:${job.target.identity}`
                    ? "Confirm stop?"
                    : "Stop"}
                </button>
              </Show>
            </div>
          </div>
        )}
      </For>
      <For each={props.work?.subagents ?? []}>
        {(run) => (
          <div class={styles.row} role="listitem" data-identity={run.target.identity}>
            <div class={styles.rowHead}>
              <span class={styles.pid}>run {run.target.runId}</span>
              <span class={styles.dim}>{run.agent}</span>
              <span class={styles.dim}>{formatDuration(Math.round(run.elapsed_ms / 1000))}</span>
            </div>
            <p class={styles.script}>{run.prompt}</p>
            <div class={styles.rowHead}>
              <span class={styles.dim}>{run.requests} requests</span>
              <span class={styles.dim}>
                {run.prompt_tokens.toLocaleString()} in
              </span>
              <span class={styles.dim}>
                {run.completion_tokens.toLocaleString()} out
              </span>
            </div>
            <div class={styles.rowActions}>
              <button
                type="button"
                class={action}
                disabled={disabled()}
                onClick={() =>
                  props.onCancelRun(run.target.runId, run.target.identity)
                }
              >
                {props.confirming === `run:${run.target.identity}`
                  ? "Confirm cancel?"
                  : "Cancel"}
              </button>
            </div>
          </div>
        )}
      </For>
      <For each={props.work?.pipelines ?? []}>
        {(pipeline) => (
          <div class={styles.row} role="listitem">
            <div class={styles.rowHead}>
              <span class={styles.pid}>pipeline {pipeline.pid}</span>
              <span class={styles.dim}>launch {pipeline.launch_id}</span>
              <span class={styles.state}>{jobStatusLabel(pipeline.status)}</span>
              <span class={styles.dim}>{formatDuration(Math.round(pipeline.elapsed_ms / 1000))}</span>
            </div>
            <Show when={pipeline.script !== ""}>
              <p class={styles.script}>{pipeline.script}</p>
            </Show>
            <For each={pipeline.stages}>
              {(stage: MayPipelineStage) => (
                <div class={styles.stage}>
                  <span class={styles.dim}>step {stage.step}</span>
                  <span class={styles.state}>{stageStatusLabel(stage.status)}</span>
                  <span class={styles.stageCommand}>{stage.command}</span>
                  <span class={styles.dim}>
                    {stage.lines.toLocaleString()} lines
                  </span>
                  <Show when={stage.retained}>
                    <button
                      type="button"
                      class={action}
                      disabled={disabled()}
                      onClick={() =>
                        props.onRead({
                          kind: "stage",
                          pid: pipeline.pid,
                          launch_id: pipeline.launch_id,
                          step: stage.step,
                          instance: pipeline.instance,
                        })
                      }
                    >
                      Read
                    </button>
                  </Show>
                </div>
              )}
            </For>
            <Show when={pipeline.expires_at != null}>
              <p class={styles.dim}>retained until {pipeline.expires_at}</p>
            </Show>
          </div>
        )}
      </For>
    </div>
  );
}

function total(work: MayBackground): number {
  return work.jobs.length + work.subagents.length + work.pipelines.length;
}

/** The output read — the decoded text plus the read's own status. */
export function OutputView(
  props: WorkViewProps & {
    /** The decoded text so far. */
    text: string;
    /** The status line at the last read. */
    status: string;
    /** Reads the next chunk from the current cursor. */
    onMore: () => void;
    /** Closes the read back to the list. */
    onBack: () => void;
  },
) {
  return (
    <div aria-label="Job output">
      <div class={styles.rowActions}>
        <button type="button" class={action} onClick={props.onBack}>
          Back
        </button>
        <button
          type="button"
          class={action}
          disabled={props.pending !== undefined}
          onClick={props.onMore}
        >
          More
        </button>
        <span class={styles.dim}>{props.status}</span>
      </div>
      <pre class={styles.output}>{props.text}</pre>
    </div>
  );
}

/** The task list — an accessible editor, draft-protected. */
export function TasksView(
  props: WorkViewProps & {
    /** The content as last read or saved. */
    saved: string | undefined;
    /** The plan in effect at the read. */
    plan: string | undefined;
    /** The live draft. */
    draft: string;
    /** Whether the draft differs from the saved text. */
    dirty: boolean;
    /** A save conflict or failure holds the draft — this says why. */
    notice: string | undefined;
    /** A newer read is waiting beside the dirty draft — Reload adopts it. */
    stale: boolean;
    onDraft: (text: string) => void;
    onSave: () => void;
    onReload: () => void;
    onDiscard: () => void;
  },
) {
  return (
    <div aria-label="Task list">
      <Show when={props.plan != null}>
        <p class={styles.dim}>Plan: {props.plan}</p>
      </Show>
      <textarea
        class={styles.editor}
        aria-label="Task list editor"
        value={props.draft}
        onInput={(event) => props.onDraft(event.currentTarget.value)}
        disabled={props.pending !== undefined}
        rows={14}
        spellcheck={false}
      />
      <div class={styles.rowActions}>
        <button
          type="button"
          class={action}
          disabled={props.pending !== undefined || !props.dirty}
          onClick={props.onSave}
        >
          Save
        </button>
        <Show when={props.stale}>
          <button
            type="button"
            class={action}
            disabled={props.pending !== undefined}
            onClick={props.onReload}
          >
            Reload
          </button>
        </Show>
        <button
          type="button"
          class={action}
          disabled={props.pending !== undefined || !props.dirty}
          onClick={props.onDiscard}
        >
          Discard draft
        </button>
        <Show when={props.dirty}>
          <span class={styles.dim}>modified</span>
        </Show>
      </div>
      <Show when={props.notice}>
        <p class={styles.refused}>{props.notice}</p>
      </Show>
    </div>
  );
}

/** The review call the parent froze on a row — identity + decision. */
export interface PrArm {
  /** The row's review handle. */
  identity: string;
  /** Merge or close. */
  decision: MayPrDecision;
}

/** Issues, pull requests and clones. */
export function RepositoriesView(
  props: WorkViewProps & {
    issues: MayIssue[] | undefined;
    prs: MayPr[] | undefined;
    clones: MayClone[] | undefined;
    /** The armed review — its row shows Confirm/Cancel, the rest hide. */
    arm: PrArm | undefined;
    /** The last review's word — submitted, merged or closed. */
    notice: string | undefined;
    /** Freeze a decision on this row. */
    onArm: (arm: PrArm) => void;
    /** Fire the armed call. */
    onConfirm: () => void;
    /** Drop the arm. */
    onCancel: () => void;
  },
) {
  const loaded = createMemo(
    () => props.issues !== undefined && props.prs !== undefined && props.clones !== undefined,
  );
  const blocked = () => props.pending !== undefined || props.busy === true;
  return (
    <div class={styles.list} aria-label="Repositories">
      <Show when={!loaded()}>
        <p class={styles.dim}>Loading…</p>
      </Show>
      <section>
        <p class={styles.groupTitle}>Issues</p>
        <For each={props.issues ?? []}>
          {(issue) => (
            <div class={styles.row}>
              <span class={styles.pid}>#{issue.number}</span>
              <span class={styles.state}>{issue.closed ? "closed" : "open"}</span>
              <span class={styles.stageCommand}>{issue.title ?? "(no title)"}</span>
            </div>
          )}
        </For>
      </section>
      <section>
        <p class={styles.groupTitle}>Pull requests</p>
        <For each={props.prs ?? []}>
          {(pr) => (
            <div class={styles.row}>
              <div class={styles.rowHead}>
                <span class={styles.pid}>#{pr.number}</span>
                <span class={styles.state}>{pr.state}</span>
                <span class={styles.dim}>{pr.backend}</span>
                <span class={styles.dim}>{pr.repo}</span>
              </div>
              <p class={styles.script}>{pr.title}</p>
              <Show when={pr.checks != null}>
                <div class={styles.rowHead}>
                  <span class={styles.dim}>{pr.checks!.passed} passed</span>
                  <span class={styles.dim}>{pr.checks!.pending} pending</span>
                  <span class={styles.dim}>{pr.checks!.failed} failed</span>
                </div>
              </Show>
              <Show when={pr.transition != null}>
                <div class={styles.rowHead}>
                  <span class={styles.dim}>{pr.transition!.kind}</span>
                  <span class={styles.dim}>{pr.transition!.actor}</span>
                  <span class={styles.dim}>{pr.transition!.time}</span>
                </div>
              </Show>
              <Show when={pr.review}>
                <Show
                  when={props.arm?.identity === pr.review!.identity}
                  fallback={
                    <div class={styles.rowActions}>
                      <Show when={pr.review!.head != null}>
                        <button
                          type="button"
                          class={action}
                          disabled={blocked() || props.arm !== undefined}
                          onClick={() =>
                            props.onArm({
                              identity: pr.review!.identity,
                              decision: "merge",
                            })
                          }
                        >
                          Merge
                        </button>
                      </Show>
                      <button
                        type="button"
                        class={action}
                        disabled={blocked() || props.arm !== undefined}
                        onClick={() =>
                          props.onArm({
                            identity: pr.review!.identity,
                            decision: "close",
                          })
                        }
                      >
                        Close
                      </button>
                      <Show when={pr.review!.head == null}>
                        <span class={styles.dim}>no head — close only</span>
                      </Show>
                    </div>
                  }
                >
                  <div class={styles.rowActions}>
                    <span class={`${styles.script} ${styles.wrapAny}`}>
                      {props.arm!.decision === "merge" ? "Merge" : "Close"} {pr.repo} #{pr.number}
                    </span>
                    <button
                      type="button"
                      class={action}
                      disabled={blocked()}
                      onClick={() => props.onConfirm()}
                    >
                      Confirm
                    </button>
                    <button
                      type="button"
                      class={action}
                      disabled={blocked()}
                      onClick={() => props.onCancel()}
                    >
                      Cancel
                    </button>
                  </div>
                  <Show when={pr.review!.head != null}>
                    <div class={styles.rowHead}>
                      <span class={`${styles.dim} ${styles.wrapAny}`}>
                        head {pr.review!.head}
                      </span>
                    </div>
                  </Show>
                </Show>
              </Show>
            </div>
          )}
        </For>
      </section>
      <Show when={props.notice}>
        <p role="status" class={styles.state}>
          {props.notice}
        </p>
      </Show>
      <section>
        <p class={styles.groupTitle}>Clones</p>
        <For each={props.clones ?? []}>
          {(clone) => (
            <div class={styles.row}>
              <span class={styles.state}>{clone.local ? "local" : "remote"}</span>
              <span class={styles.stageCommand}>{clone.source}</span>
              <span class={styles.dim}>{clone.path}</span>
            </div>
          )}
        </For>
      </section>
    </div>
  );
}

/** The session's swarm board — members and recent messages. */
export function SwarmView(
  props: WorkViewProps & {
    boards: MayBoard[] | undefined;
  },
) {
  return (
    <div class={styles.list} aria-label="Swarm board">
      <Show when={props.boards != null && props.boards.length === 0}>
        <p class={styles.empty}>No swarm board claims this session.</p>
      </Show>
      <For each={props.boards ?? []}>
        {(board) => (
          <div class={styles.row}>
            <div class={styles.rowHead}>
              <span class={styles.pid}>{board.name}</span>
              <span class={styles.dim}>epoch {board.epoch}</span>
              <span class={styles.dim}>seq {board.max_seq}</span>
            </div>
            <dl class={styles.metrics}>
              <For each={board.members}>
                {(member) => (
                  <Row label={member.name}>
                    {member.activity}
                    {member.roots.length > 0 ? ` — ${member.roots.join(", ")}` : ""}
                  </Row>
                )}
              </For>
            </dl>
            <For each={board.messages}>
              {(message) => (
                <div class={styles.stage}>
                  <span class={styles.dim}>#{message.seq}</span>
                  <span class={styles.state}>{message.kind}</span>
                  <span class={styles.dim}>{message.sender}</span>
                  <span class={styles.stageCommand}>{message.body}</span>
                </div>
              )}
            </For>
          </div>
        )}
      </For>
    </div>
  );
}
