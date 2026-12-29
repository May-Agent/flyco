import { For, Show, createEffect, createSignal } from "solid-js";
import type { MayAcpChoice, MayAcpDraft, MayWorkspaceRequest, MayWorkspaceView } from "../api/client";
import CommandArguments from "./CommandArguments";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

interface Connections<K extends "mcp" | "acp"> {
  view: Extract<MayWorkspaceView, { kind: K }>;
  pending: boolean;
  onRequest: (request: MayWorkspaceRequest) => void;
}

export function McpServers(props: Connections<"mcp">) {
  return (
    <>
      <div class={styles.row}>
        <strong>Mounted MCP servers</strong>
        <a class={actions.action} href="/settings/tools">Manage registry</a>
      </div>
      <For each={props.view.servers} fallback={<span class={styles.empty}>No mounted servers</span>}>
        {(server) => (
          <div class={styles.skill}>
            <div class={styles.row}>
              <strong>{server.name}</strong>
              <span class={styles.badge}>{server.status.state}</span>
              {server.status.state === "connected" && (
                <span class={styles.meta}>{server.status.tool_count} tools</span>
              )}
            </div>
            <button type="button" class={actions.action}
              disabled={props.pending || server.status.state === "unavailable" || server.status.state === "connecting"}
              onClick={() => props.onRequest({
                kind: "reconnect_mcp", name: server.name, revision: props.view.revision,
              })}>
              Reconnect {server.name}
            </button>
          </div>
        )}
      </For>
    </>
  );
}

interface AgentProps extends Connections<"acp"> {
  choice: MayAcpChoice | undefined;
  clearChoice: () => void;
  onDirty: (dirty: boolean) => void;
}

export function AcpAgents(props: AgentProps) {
  const [draft, setDraft] = createSignal<MayAcpDraft>();
  const [armed, setArmed] = createSignal<string>();
  createEffect(() => {
    if (props.pending) setArmed(undefined);
  });
  function edit(value?: MayAcpDraft) {
    props.clearChoice();
    props.onDirty(value !== undefined);
    setArmed(undefined);
    setDraft(value ? { ...value, model: null, mode: null } : undefined);
  }
  function connect(value: MayAcpDraft) {
    if (props.pending || !value.name.trim() || !value.command.trim()) return;
    props.clearChoice();
    setDraft(value);
    props.onRequest({
      kind: "connect_acp", revision: props.view.revision,
      draft: { ...value, name: value.name.trim(), command: value.command.trim() },
    });
  }
  return (
    <Show when={draft()} fallback={
      <>
        <div class={styles.row}>
          <strong>ACP agents</strong>
          <button type="button" class={actions.action} disabled={props.pending}
            onClick={() => edit({ name: "", command: "", args: [] })}>
            Custom agent
          </button>
        </div>
        <For each={props.view.connected} fallback={<span class={styles.empty}>No connected agents</span>}>
          {(agent) => (
            <div class={styles.skill}>
              <div class={styles.row}>
                <strong>{agent.name}</strong>
                <span class={styles.badge}>Connected</span>
                <Show when={agent.model}><span>Model: {agent.model}</span></Show>
                <Show when={agent.mode}><span>Mode: {agent.mode}</span></Show>
              </div>
              <Show when={armed() === agent.name} fallback={
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => setArmed(agent.name)}>Disconnect {agent.name}</button>
              }>
                <div class={styles.row}>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => {
                      setArmed(undefined);
                      props.onRequest({ kind: "disconnect_acp", revision: props.view.revision, name: agent.name });
                    }}>Confirm disconnect {agent.name}</button>
                  <button type="button" class={actions.action} disabled={props.pending}
                    onClick={() => setArmed(undefined)}>Cancel</button>
                </div>
              </Show>
            </div>
          )}
        </For>
        <For each={props.view.detected}>
          {(agent) => (
            <div class={styles.skill}>
              <strong>{agent.name}</strong>
              <span class={styles.meta}>{agent.version}</span>
              <Show when={agent.connectedAs} fallback={
                <button type="button" class={actions.action} disabled={props.pending}
                  onClick={() => edit({
                    name: agent.command.split("/").at(-1) ?? "",
                    command: agent.command, args: agent.args,
                  })}>Set up {agent.name}</button>
              }>
                <span>Connected as {agent.connectedAs}</span>
              </Show>
            </div>
          )}
        </For>
      </>
    }>
      {(current) => (
        <>
          <label class={styles.view}>Connection name
            <input class={styles.field} autocomplete="off" disabled={props.pending}
              value={current().name} onInput={(e) => edit({ ...current(), name: e.currentTarget.value })} />
          </label>
          <label class={styles.view}>Agent command
            <input class={styles.field} autocomplete="off" spellcheck={false} disabled={props.pending}
              value={current().command} onInput={(e) => edit({ ...current(), command: e.currentTarget.value })} />
          </label>
          <CommandArguments args={current().args} disabled={props.pending}
            row={styles.row} field={styles.field} button={actions.action}
            onChange={(args) => edit({ ...current(), args })} />
          <Show when={current().model}><span>Model: {current().model}</span></Show>
          <Show when={current().mode}><span>Mode: {current().mode}</span></Show>
          <Show when={props.choice} fallback={
            <button type="button" class={actions.action}
              disabled={props.pending || !current().name.trim() || !current().command.trim()}
              onClick={() => connect(current())}>Connect agent</button>
          }>
            {(choice) => (
              <>
                <strong>{choice().code === "model_required" ? "Choose model" : "Choose mode"}</strong>
                <For each={choice().valid}>
                  {(value) => (
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => connect(choice().code === "model_required"
                        ? { ...current(), model: value } : { ...current(), mode: value })}>
                      {value}
                    </button>
                  )}
                </For>
              </>
            )}
          </Show>
          <button type="button" class={actions.action} disabled={props.pending}
            onClick={() => edit()}>Cancel</button>
        </>
      )}
    </Show>
  );
}
