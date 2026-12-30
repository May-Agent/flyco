import { For, Show, createEffect, createSignal, on } from "solid-js";
import type {
  MayAnswer, MayRulesSource, MayWorkspaceRequest, MayWorkspaceView,
} from "../api/client";
import MayQuestions from "./MayQuestions";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

const sources: Array<{ id: MayRulesSource; label: string }> = [
  { id: "claude", label: "Claude Code" },
  { id: "codex", label: "Codex" },
];

type RulesView = Extract<MayWorkspaceView, { kind: "rules" }>;

/** The rules-import sheet — a signed preview, the live child state and
 *  every mutation bound to the loaded revision. */
export default function MayRules(props: {
  rules: RulesView | undefined;
  source: MayRulesSource;
  pending: boolean;
  notice: string | undefined;
  onSource: (source: MayRulesSource) => void;
  onRequest: (request: MayWorkspaceRequest) => void;
  onBack: () => void;
}) {
  const [confirming, setConfirming] = createSignal<"import" | "allow" | "deny" | "stop">();
  const [showQuestions, setShowQuestions] = createSignal(false);
  // Only a new payload (or one blanked on disconnect) disarms — a
  // refresh that returns the same sheet keeps nothing armed anyway,
  // and a stale click can never fire against a view that moved on.
  createEffect(on(() => props.rules, () => {
    setConfirming(undefined);
    setShowQuestions(false);
  }));
  const rules = () => props.rules?.rules;
  const revision = () => rules()?.revision ?? "";
  const send = (request: MayWorkspaceRequest) => {
    setConfirming(undefined);
    props.onRequest(request);
  };
  const submitAnswers = (request: string, answers: MayAnswer[]) => send({
    kind: "answer_rules", source: props.source, revision: revision(), request, answers,
  });
  const copyable = (r: RulesView["rules"]) =>
    r.has_rules || r.skills.some((name) => !r.skipped.includes(name));
  const confirmText = (action: "import" | "allow" | "deny" | "stop") => {
    if (action === "allow") return "Allow the pending approval?";
    if (action === "deny") return "Deny the pending approval?";
    if (action === "stop") return "Stop the import session?";
    const label = sources.find((s) => s.id === props.source)?.label;
    if (rules()?.has_rules) {
      return `Import ${label} rules and skills? A model turn starts and replaces global May AGENTS.md for all profiles.`;
    }
    return `Import ${label} skills?`;
  };

  return (
    <div class={styles.view} role="group" aria-label="Rules import">
      <div class={actions.actions}>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={props.onBack}>Back</button>
        <For each={sources}>{(item) =>
          <button type="button" class={actions.action}
            aria-pressed={props.source === item.id}
            disabled={props.pending}
            onClick={() => { setConfirming(undefined); setShowQuestions(false); props.onSource(item.id); }}>
            {item.label}
          </button>
        }</For>
        <button type="button" class={actions.action} disabled={props.pending}
          onClick={() => send({ kind: "rules", source: props.source })}>Refresh</button>
      </div>
      <Show when={props.notice}>{(notice) => <p role="alert">{notice()}</p>}</Show>
      <Show when={rules()} keyed>{(r) => (
        <>
          <div class={styles.list}>
            <p>Profile: {r.profile}</p>
            <p>Model: {r.model}{r.effort ? ` (${r.effort})` : ""}</p>
            <p>State: {r.state === "other_active" ? "other agent importing" : r.state}</p>
            <p>{r.has_rules ? "Global rules found" : "No global rules file"}</p>
            <p>May AGENTS.md {r.has_global ? "exists" : "absent"}</p>
          </div>
          <Show when={r.skills.length > 0}>
            <ul class={styles.list}>
              <For each={r.skills}>{(name) => (
                <li>
                  {r.imported.includes(name) ? `copied ${name}` :
                   r.skipped.includes(name) ? `skipped ${name}` : name}
                </li>
              )}</For>
            </ul>
          </Show>
          <Show when={r.approval}>{(approval) => (
            <section aria-label="Pending approval">
              <p><strong>{approval().kind}</strong></p>
              <pre>{approval().detail}</pre>
              <Show when={approval().reason}><p>{approval().reason}</p></Show>
            </section>
          )}</Show>
          <Show when={showQuestions()}>
            <MayQuestions
              sets={r.questions}
              pending={props.pending ? "workspace" : undefined}
              notice={props.notice}
              onBack={() => setShowQuestions(false)}
              onRefresh={() => send({ kind: "rules", source: props.source })}
              onSubmit={submitAnswers}
            />
          </Show>
          <div class={actions.actions}>
            <Show when={(r.state === "ready" || r.state === "idle") && copyable(r)}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setConfirming("import")}>
                {r.has_rules ? "Import rules and skills" : "Import skills"}
              </button>
            </Show>
            <Show when={r.questions.length > 0}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setShowQuestions(true)}>Questions ({r.questions.length})</button>
            </Show>
            <Show when={r.approval}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setConfirming("allow")}>Allow</button>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setConfirming("deny")}>Deny</button>
            </Show>
            <Show when={r.state === "running" || r.state === "waiting"}>
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => setConfirming("stop")}>Stop import</button>
            </Show>
          </div>
          <Show when={confirming()} keyed>{(action) => (
            <p role="alert">
              {confirmText(action)}
              <button type="button" class={actions.action} disabled={props.pending}
                onClick={() => {
                  const source = props.source;
                  const rev = revision();
                  send(
                    action === "import" ? { kind: "import_rules", source, revision: rev } :
                    action === "stop" ? { kind: "stop_rules", source, revision: rev } :
                    { kind: "decide_rules", source, revision: rev, approved: action === "allow" },
                  );
                }}>Confirm</button>
              <button type="button" class={actions.action} onClick={() => setConfirming(undefined)}>Cancel</button>
            </p>
          )}</Show>
        </>
      )}</Show>
      <Show when={rules() === undefined && props.pending}>
        <div class={styles.empty}>Loading…</div>
      </Show>
    </div>
  );
}
