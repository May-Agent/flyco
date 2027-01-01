import { For, Show, createSignal } from "solid-js";
import type { MayAcpChoice, MayWorkspaceRequest, MayWorkspaceView } from "../api/client";
import { AcpAgents, McpServers } from "./MayConnections";
import MaySettingsEditor from "./MaySettingsEditor";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

interface Props {
  tool: Exclude<MayWorkspaceView, { kind: "library" | "file" | "diagnostics" | "access" | "secrets" | "rules" | "sleep" | "schedules" | "bots" | "ssh" | "peers" | "peer_result" | "native_peers" | "native_peer_result" }>;
  choice: MayAcpChoice | undefined;
  clearChoice: () => void;
  pending: boolean;
  notice: string | undefined;
  dirty: boolean;
  onDirty: (dirty: boolean) => void;
  onRequest: (request: MayWorkspaceRequest) => void;
  onRefresh: () => void;
  onBack: () => void;
}

// The parent keys this editor by the server reply. A draft and its
// revision stay paired until an explicit reload or a successful edit.
export default function MayWorkspace(props: Props) {
  const tool = props.tool;
  const initial = tool.kind === "home_memory" ? tool.content : "";
  const [draft, setDraft] = createSignal(initial);
  const [armed, setArmed] = createSignal<string>();
  function edit(text: string) {
    setArmed(undefined);
    setDraft(text);
    props.onDirty(text !== initial);
  }
  return (
    <div class={styles.view} aria-busy={props.pending}>
      <div class={styles.head}>
        <button type="button" class={actions.action} disabled={props.pending} onClick={props.onBack}>
          {props.dirty ? "Discard & back" : "Profiles"}
        </button>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => { setArmed(undefined); props.onRefresh(); }}>
          {props.dirty ? "Discard & reload" : "Refresh"}
        </button>
      </div>
      <Show when={props.notice}>
        <div role="alert" class={styles.notice}>{props.notice}</div>
      </Show>
      {tool.kind === "settings" ? (
        <MaySettingsEditor view={tool} pending={props.pending}
          onDirty={props.onDirty} onRequest={props.onRequest} />
      ) : tool.kind === "mcp" ? (
        <McpServers view={tool} pending={props.pending} onRequest={props.onRequest} />
      ) : tool.kind === "acp" ? (
        <AcpAgents view={tool} pending={props.pending} onRequest={props.onRequest}
          choice={props.choice} clearChoice={props.clearChoice} onDirty={props.onDirty} />
      ) : tool.kind === "home_memory" ? (
        <>
          <label class={styles.view}>
            Home memory (all profiles)
            <textarea
              rows={10}
              class={styles.document}
              spellcheck={false}
              autocomplete="off"
              value={draft()}
              disabled={props.pending}
              onInput={(event) => edit(event.currentTarget.value)}
            />
          </label>
          <button type="button" class={actions.action} disabled={props.pending || !props.dirty}
            onClick={() => props.onRequest({
              kind: "save_home_memory", revision: tool.revision, content: draft(),
            })}>
            Save home memory
          </button>
        </>
      ) : (
        <>
          <strong class={styles.target}>Skills: {tool.name}</strong>
          <label class={styles.view}>
            Skill repository
            <input
              class={styles.field}
              type="text"
              autocomplete="off"
              spellcheck={false}
              value={draft()}
              disabled={props.pending}
              onInput={(event) => edit(event.currentTarget.value)}
            />
          </label>
          <button type="button" class={actions.action} disabled={props.pending || !draft().trim()}
            onClick={() => props.onRequest({
              kind: "install_skills", profile: tool.profile, revision: tool.revision, repo: draft().trim(),
            })}>
            Install skills
          </button>
          <For each={tool.skills} fallback={<div class={styles.empty}>No skills installed</div>}>
            {(skill) => (
              <section class={styles.skill}>
                <strong>{skill.name}</strong>
                <span class={styles.meta}>{skill.source}</span>
                <span>{skill.description}</span>
                <div class={styles.row}>
                  <Show when={armed() === skill.dirName} fallback={
                    <button type="button" class={actions.action} disabled={props.pending || props.dirty}
                      onClick={() => setArmed(skill.dirName)}>
                      Remove {skill.dirName}
                    </button>
                  }>
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => {
                        setArmed(undefined);
                        props.onRequest({
                          kind: "remove_skill", profile: tool.profile,
                          revision: tool.revision, directory: skill.dirName,
                        });
                      }}>
                      Confirm removal of {skill.dirName}
                    </button>
                    <button type="button" class={actions.action} disabled={props.pending}
                      onClick={() => setArmed(undefined)}>
                      Cancel
                    </button>
                  </Show>
                </div>
              </section>
            )}
          </For>
        </>
      )}
    </div>
  );
}
