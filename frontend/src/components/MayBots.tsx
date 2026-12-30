import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MayBot, MayBotChange, MayBotEntry, MayBotSelection, MayBotTab,
  MayWorkspaceRequest, MayWorkspaceView,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

type BotsView = Extract<MayWorkspaceView, { kind: "bots" }>;
type Sheet = BotsView["sheet"];

const TABS: { tab: MayBotTab; label: string }[] = [
  { tab: "messages", label: "Messages" },
  { tab: "trace", label: "Trace" },
  { tab: "inbox", label: "Inbox" },
  { tab: "delegates", label: "Delegates" },
  { tab: "approvals", label: "Approvals" },
  { tab: "schedules", label: "Schedules" },
  { tab: "memory", label: "Memory" },
  { tab: "history", label: "History" },
];

/** The armed confirm — revision, selection and change frozen at arm
 * time; the row it names re-renders inert inside the review. A
 * denial's reason is the one field still editable until Confirm. */
interface Arm {
  label: string;
  request: Extract<MayWorkspaceRequest, { kind: "change_bot" }>;
  entry: MayBotEntry | undefined;
}

function armLabel(change: MayBotChange): string {
  switch (change.kind) {
    case "create": return `Create ${change.draft.name}`;
    case "edit": return `Save the edits to ${change.draft.name}`;
    case "enable": return change.enabled ? "Enable this bot" : "Disable this bot";
    case "remove": return "Remove this bot";
    case "message": return "Send this message to this bot";
    case "decide": return change.approved ? "Approve this request — human review" : "Deny this request — human review";
    case "stop_delegate": return "Stop this delegate";
    case "remove_schedule": return "Remove this schedule";
  }
}

function botState(bot: MayBot): string {
  if (!bot.enabled || bot.state === "disabled") return "disabled";
  return bot.state;
}

function selectedBot(sheet: Sheet): MayBot | undefined {
  const selected = sheet.selected;
  return selected == null ? undefined : sheet.bots.find((bot) => bot.target === selected.target);
}

/** One panel row — the card carries its own actions, never the bar;
 * `inert` hides them (the armed review borrows the row's render). */
function EntryRow(props: {
  entry: MayBotEntry;
  pending: boolean;
  inert?: boolean;
  onAction: (change: MayBotChange) => void;
}) {
  const e = () => props.entry;
  return (
    <div class={styles.card}>
      <Show when={e().kind === "message"}>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "message" }>).role}</div>
        <pre class={styles.document}>{(e() as Extract<MayBotEntry, { kind: "message" }>).content}</pre>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "message" }>).at}</div>
      </Show>
      <Show when={e().kind === "trace"}>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "trace" }>).event}</div>
        <pre class={styles.document}>{(e() as Extract<MayBotEntry, { kind: "trace" }>).content}</pre>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "trace" }>).at}</div>
      </Show>
      <Show when={e().kind === "inbox"}>
        <div class={styles.meta}>
          {(e() as Extract<MayBotEntry, { kind: "inbox" }>).event}
          {" from "}{(e() as Extract<MayBotEntry, { kind: "inbox" }>).sender ?? "-"}
          {" — "}{(e() as Extract<MayBotEntry, { kind: "inbox" }>).consumed ? "consumed" : "queued"}
        </div>
        <pre class={styles.document}>{(e() as Extract<MayBotEntry, { kind: "inbox" }>).content}</pre>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "inbox" }>).at}</div>
      </Show>
      <Show when={e().kind === "delegate"}>
        {(() => {
          const row = e() as Extract<MayBotEntry, { kind: "delegate" }>;
          return (
            <>
              <div class={styles.meta}>{row.name} — {row.status}</div>
              <div class={styles.meta}>{row.agent_id}</div>
              <div class={styles.meta}>{row.elapsed_ms}ms elapsed</div>
              <div class={styles.meta}>{row.prompt_tokens} prompt tokens</div>
              <div class={styles.meta}>{row.completion_tokens} completion tokens</div>
              <Show when={row.command}><pre class={styles.document}>{row.command}</pre></Show>
              <Show when={row.output}><pre class={styles.document}>{row.output}</pre></Show>
              <Show when={row.status === "running" && !props.inert}>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => props.onAction({ kind: "stop_delegate", target: row.target })}>
                  Stop {row.name}
                </button>
              </Show>
            </>
          );
        })()}
      </Show>
      <Show when={e().kind === "approval"}>
        {(() => {
          const row = e() as Extract<MayBotEntry, { kind: "approval" }>;
          return (
            <>
              <div class={styles.meta}>{row.gate} — human review</div>
              <div class={styles.meta}>{row.requester_kind}:{row.requester_id}</div>
              <pre class={styles.document}>{row.subject}</pre>
              <Show when={row.reason}><div class={styles.meta}>reason: {row.reason}</div></Show>
              <div class={styles.meta}>{row.status}<Show when={row.note}> — {row.note}</Show></div>
              <Show when={(row.status === "pending_bot" || row.status === "escalated") && !props.inert}>
                <div class={actions.actions}>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => props.onAction({ kind: "decide", target: row.target, approved: true })}>
                    Approve
                  </button>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => props.onAction({ kind: "decide", target: row.target, approved: false, reason: null })}>
                    Deny
                  </button>
                </div>
              </Show>
            </>
          );
        })()}
      </Show>
      <Show when={e().kind === "schedule"}>
        {(() => {
          const row = e() as Extract<MayBotEntry, { kind: "schedule" }>;
          return (
            <>
              <div class={styles.meta}>{row.name} — {row.enabled ? "enabled" : "disabled"}</div>
              <Show when={row.cron}><div class={styles.meta}>cron: {row.cron}</div></Show>
              <Show when={row.run_at}><div class={styles.meta}>at: {row.run_at}</div></Show>
              <Show when={row.next_fire}><div class={styles.meta}>next: {row.next_fire}</div></Show>
              <pre class={styles.document}>{row.prompt}</pre>
              <Show when={!props.inert}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => props.onAction({ kind: "remove_schedule", target: row.target })}>
                Remove {row.name}
              </button>
              </Show>
            </>
          );
        })()}
      </Show>
      <Show when={e().kind === "memory"}>
        <div class={styles.meta}>{(e() as Extract<MayBotEntry, { kind: "memory" }>).path}</div>
        <pre class={styles.document}>{(e() as Extract<MayBotEntry, { kind: "memory" }>).content}</pre>
      </Show>
      <Show when={e().kind === "commit"}>
        {(() => {
          const row = e() as Extract<MayBotEntry, { kind: "commit" }>;
          return (
            <>
              <div class={styles.meta}>{row.sha} — {row.author} — {row.at}</div>
              <div class={styles.meta}>{row.subject}</div>
              <pre class={styles.document}>{row.message}</pre>
            </>
          );
        })()}
      </Show>
    </div>
  );
}

export function MayBots(props: {
  sheet: Sheet | undefined;
  pending: boolean;
  notice: string | undefined;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [arm, setArm] = createSignal<Arm>();
  const [editing, setEditing] = createSignal<"new" | "edit">();
  const [name, setName] = createSignal("");
  const [persona, setPersona] = createSignal("");
  const [model, setModel] = createSignal("");
  const [message, setMessage] = createSignal("");
  const [reason, setReason] = createSignal("");
  // A fresh sheet or revision drops every draft and arm — signed
  // intent never rebases onto a new revision.
  createEffect(on(() => props.sheet?.revision, () => {
    setArm(undefined);
    setEditing(undefined);
    setName("");
    setPersona("");
    setModel("");
    setMessage("");
    setReason("");
  }));
  const sheet = () => props.sheet;
  const bot = () => (sheet() === undefined ? undefined : selectedBot(sheet()!));
  // Arm freezes the whole request — revision, selection and the
  // change — plus the row it names for the review. The denial reason
  // starts blank and only a deny keeps an editable slot.
  const armChange = (change: MayBotChange, entry?: MayBotEntry) => {
    const current = sheet();
    if (current === undefined) return;
    setReason("");
    setArm({
      label: armLabel(change),
      request: {
        kind: "change_bot",
        revision: current.revision,
        selected: current.selected ?? null,
        change,
      },
      entry,
    });
  };
  // Confirm sends the frozen request; a denial joins the still-open
  // reason field, everything else fires verbatim.
  const send = () => {
    const armed = arm();
    if (armed === undefined) return;
    let request = armed.request;
    const change = request.change;
    if (change.kind === "decide" && !change.approved) {
      const note = reason().trim();
      request = { ...request, change: { ...change, reason: note === "" ? null : note } };
    }
    setArm(undefined);
    props.onRequest(request);
  };
  const select = (target: string, tab: MayBotTab) => {
    props.onRequest({ kind: "bots", selected: { target, tab } satisfies MayBotSelection });
  };
  const draft = () => ({ name: name().trim(), persona: persona(), model: model() });
  const draftOk = () => draft().name !== "" && draft().model !== "";
  const startEdit = () => {
    const current = bot();
    if (current === undefined) return;
    setEditing("edit");
    setName(current.draft.name);
    setPersona(current.draft.persona);
    setModel(current.draft.model);
  };

  return (
    <div class={styles.view} role="group" aria-label="May bots">
      <div class={styles.head}>
        <h3>May bots</h3>
        <Show when={sheet()}><span class={styles.meta}>profile {sheet()!.profile}</span></Show>
        <button type="button" class={actions.action} disabled={props.pending} onClick={props.onBack}>
          Back
        </button>
      </div>
      <Show when={props.notice}>
        <div class={styles.notice}>{props.notice}
          <button type="button" class={actions.action} disabled={props.pending}
            onClick={() => props.onRequest({ kind: "bots", selected: sheet()?.selected ?? null })}>
            Refresh
          </button>
        </div>
      </Show>
      <Show when={sheet() === undefined && props.pending}><p class={styles.meta}>Loading…</p></Show>
      <Show when={sheet()}>
        {(s) => (
          <>
            <Show when={arm() === undefined}>
            <Show when={!s().selected}>
              <For each={s().bots}>
                {(row) => (
                  <button type="button" class={styles.row} disabled={props.pending}
                    onClick={() => select(row.target, "messages")}>
                    <div class={styles.meta}>{row.draft.name} — {botState(row)}</div>
                    <div class={styles.meta}>{row.agentId}</div>
                    <div class={styles.meta}>{row.draft.model}</div>
                    <div class={styles.meta}>inbox {row.pendingInbox} approvals {row.pendingApprovals} delegates {row.activeDelegates}</div>
                  </button>
                )}
              </For>
              <Show when={s().bots.length === 0}><p class={styles.empty}>No bots yet.</p></Show>
              <button type="button" class={actions.action} disabled={props.pending || s().models.length === 0}
                onClick={() => { setEditing("new"); setName(""); setPersona(""); setModel(""); }}>
                New bot
              </button>
            </Show>
            <Show when={s().selected}>
              <Show when={bot()}>
                {(row) => (
                  <div class={styles.card}>
                    <div class={styles.meta}>{row().draft.name} — {botState(row())}</div>
                    <div class={styles.meta}>{row().agentId}</div>
                    <div class={styles.meta}>{row().draft.model}</div>
                    <div class={styles.meta}>Human review: unsafe commands, SSH, publishing, workspace</div>
                  </div>
                )}
              </Show>
              <div class={actions.actions} role="tablist">
                <For each={TABS}>
                  {(item) => (
                    <button type="button" class={actions.action} role="tab"
                      disabled={props.pending}
                      aria-selected={s().selected?.tab === item.tab}
                      onClick={() => select(s().selected!.target, item.tab)}>
                      {item.label}
                    </button>
                  )}
                </For>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => props.onRequest({ kind: "bots", selected: null })}>
                  All bots
                </button>
              </div>
              <For each={s().entries}>
                {(entry) => <EntryRow entry={entry} pending={props.pending || arm() !== undefined} onAction={(change) => armChange(change, entry)} />}
              </For>
              <Show when={s().entries.length === 0}><p class={styles.empty}>Nothing on this panel.</p></Show>
            </Show>
            <Show when={editing() !== undefined}>
              <fieldset disabled={props.pending || arm() !== undefined} class={styles.settings}>
                <label>Name
                  <input aria-label="Bot name" value={name()}
                    onInput={(e) => setName(e.currentTarget.value)} required />
                </label>
                <label>Persona
                  <textarea class={styles.document} aria-label="Persona" rows={4} value={persona()}
                    onInput={(e) => setPersona(e.currentTarget.value)} />
                </label>
                <label>Model
                  <select aria-label="Model" value={model()} onChange={(e) => setModel(e.currentTarget.value)} required>
                    <option value="" disabled>pick a catalog model</option>
                    <For each={s().models}>{(m) => <option value={m}>{m}</option>}</For>
                  </select>
                </label>
              </fieldset>
              <div class={actions.actions}>
                <button type="button" class={actions.action} disabled={props.pending || !draftOk()}
                  onClick={() => armChange(editing() === "new"
                    ? { kind: "create", draft: draft() }
                    : { kind: "edit", draft: draft() })}>
                  {editing() === "new" ? "Create bot" : "Save edits"}
                </button>
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => setEditing(undefined)}>Cancel</button>
              </div>
            </Show>
            <Show when={s().selected && editing() === undefined}>
              <fieldset disabled={props.pending || arm() !== undefined} class={styles.settings}>
                <label>Message to {bot()?.draft.name ?? "the bot"}
                  <textarea class={styles.document} aria-label="Message" rows={3} value={message()}
                    onInput={(e) => setMessage(e.currentTarget.value)} />
                </label>
              </fieldset>
              <div class={actions.actions}>
                <button type="button" class={actions.action}
                  disabled={props.pending || arm() !== undefined || message().trim() === ""}
                  onClick={() => armChange({ kind: "message", content: message() })}>
                  Send message
                </button>
                <button type="button" class={actions.action} disabled={props.pending || arm() !== undefined}
                  onClick={startEdit}>Edit</button>
                <button type="button" class={actions.action} disabled={props.pending || arm() !== undefined}
                  onClick={() => armChange({ kind: "enable", enabled: !bot()!.enabled })}>
                  {bot()!.enabled ? "Disable" : "Enable"}
                </button>
                <button type="button" class={actions.action} disabled={props.pending || arm() !== undefined || bot()!.enabled}
                  onClick={() => armChange({ kind: "remove" })}>Remove</button>
              </div>
            </Show>
            </Show>
          </>
        )}
      </Show>
      <Show when={arm()}>
        {(armed) => (
          <div class={styles.card} role="group" aria-label="Review">
            <div class={styles.meta}>{armed().label}</div>
            <Show when={bot()}>
              {(row) => (
                <>
                  <div class={styles.meta}>{row().draft.name}</div>
                  <div class={styles.meta}>{row().draft.model}</div>
                </>
              )}
            </Show>
            <Show when={armed().entry}>
              {(row) => <EntryRow entry={row()} pending={false} inert onAction={() => {}} />}
            </Show>
            <Show when={armed().request.change.kind === "create" || armed().request.change.kind === "edit"}>
              {(() => {
                const change = armed().request.change;
                if (change.kind !== "create" && change.kind !== "edit") return undefined;
                const draft = change.draft;
                return (
                  <div class={styles.card}>
                    <div class={styles.meta}>{draft.name}</div>
                    <pre class={styles.document}>{draft.persona}</pre>
                    <div class={styles.meta}>{draft.model}</div>
                  </div>
                );
              })()}
            </Show>
            <Show when={armed().request.change.kind === "message"}>
              <pre class={styles.document}>
                {(armed().request.change as { kind: "message"; content: string }).content}
              </pre>
            </Show>
            <Show when={armed().request.change.kind === "decide" && !(armed().request.change as { kind: "decide"; approved: boolean }).approved}>
              <fieldset disabled={props.pending} class={styles.settings}>
                <label>Denial reason
                  <input aria-label="Denial reason" value={reason()}
                    onInput={(e) => setReason(e.currentTarget.value)} />
                </label>
              </fieldset>
            </Show>
            <div class={actions.actions}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={send}>Confirm</button>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setArm(undefined)}>Cancel</button>
            </div>
          </div>
        )}
      </Show>
    </div>
  );
}
