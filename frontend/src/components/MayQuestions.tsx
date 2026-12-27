/**
 * The May questions surface in the PWA: the sets a session waits on,
 * answered inside the May chip's panel.
 *
 * An answer — a pick, a typed text or a supplied secret — lives only in
 * its card until the set's own explicit Submit posts it. Nothing typed
 * here reaches the composer, the transcript or another client's stream;
 * secrets render masked by the input itself, die with the view, and are
 * wiped the moment a submit leaves.
 */
import { For, Show, createSignal } from "solid-js";
import type { MayAnswer, MayQuestion, MayQuestionSet } from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayQuestions.module.css";

/** The wire answers — built only when every question is answered; a
 *  hole fails closed, never a declined. */
function wireAnswers(
  questions: MayQuestion[],
  answers: Array<MayAnswer | undefined>,
): MayAnswer[] | undefined {
  if (answers.length !== questions.length || answers.some((answer) => answer === undefined)) {
    return undefined;
  }
  return answers as MayAnswer[];
}

/** One set's card — its questions and the answers gathered so far. The
 *  set is looked up live by its request id, so a refresh reordering the
 *  list keeps this card's draft on its own set. */
function QuestionCard(props: {
  set: () => MayQuestionSet;
  pending: () => string | undefined;
  onSubmit: (request: string, answers: MayAnswer[]) => void;
}) {
  const [answers, setAnswers] = createSignal<Array<MayAnswer | undefined>>(
    Array.from({ length: props.set().questions.length }),
  );

  /** One question's new answer — any later write replaces an earlier. */
  const answer = (at: number, next: MayAnswer | undefined) => {
    setAnswers((current) => {
      const copy = current.slice();
      copy[at] = next;
      return copy;
    });
  };

  /** One option toggled — single-select picks, multi toggles. */
  const toggle = (at: number, option: string) => {
    const question = props.set().questions[at];
    if (question === undefined) {
      return;
    }
    const current = answers()[at];
    const values = current?.kind === "selected" ? current.values : [];
    const next = question.multi_select
      ? values.includes(option)
        ? values.filter((value) => value !== option)
        : [...values, option]
      : [option];
    answer(at, { kind: "selected", values: next });
  };

  const complete = () =>
    answers().every((answer, at) => {
      const question = props.set().questions[at];
      if (answer === undefined || question === undefined) {
        return false;
      }
      if (answer.kind === "selected") {
        return (
          answer.values.length > 0 &&
          answer.values.length <= (question.multi_select ? Infinity : 1) &&
          answer.values.every((value) => question.options.includes(value))
        );
      }
      if (answer.kind === "custom") {
        return answer.text.trim().length > 0;
      }
      // A decline only ever stands on a secret question.
      return answer.kind === "declined" && question.secret != null;
    });

  /** The explicit submit — the wire answers or nothing; supplied
   *  secrets leave the card with the send. */
  const submit = () => {
    const set = props.set();
    const built = wireAnswers(set.questions, answers());
    if (built === undefined) {
      return;
    }
    props.onSubmit(set.request, built);
    setAnswers((current) =>
      current.map((entry, at) =>
        set.questions[at]?.secret != null && entry?.kind === "custom"
          ? undefined
          : entry,
      ),
    );
  };

  return (
    <section class={styles.card}>
      <Show when={props.set().blocking}>
        <div class={styles.blocking}>waiting on these answers</div>
      </Show>
      <For each={props.set().questions}>
        {(question, at) => {
          const index = at();
          return (
            <fieldset class={styles.field}>
              <legend class={styles.question}>
                <Show when={question.section !== ""}>
                  <span class={styles.section}>{question.section}</span>
                </Show>
                {question.question}
              </legend>
              <Show when={question.secret}>
                {(secret) => (
                  <div class={styles.secretAsk}>
                    <span class={styles.secretName}>{secret().name}</span>
                    <span class={styles.secretScope}>{secret().scope}</span>
                  </div>
                )}
              </Show>
              <Show when={question.options.length > 0}>
                <For each={question.options}>
                  {(option) => {
                    const checked = () => {
                      const current = answers()[index];
                      return current?.kind === "selected" && current.values.includes(option);
                    };
                    return (
                      <label class={styles.option}>
                        <input
                          type={question.multi_select ? "checkbox" : "radio"}
                          name={`${props.set().request}-${index}`}
                          checked={checked()}
                          disabled={props.pending() !== undefined}
                          onChange={() => toggle(index, option)}
                        />
                        {option}
                      </label>
                    );
                  }}
                </For>
              </Show>
              <div class={styles.customRow}>
                <input
                  class={styles.custom}
                  type={question.secret == null ? "text" : "password"}
                  autocomplete={question.secret == null ? "off" : "new-password"}
                  placeholder={
                    question.secret != null
                      ? `${question.secret.name}…`
                      : "or type an answer…"
                  }
                  aria-label={
                    question.secret != null
                      ? `${question.secret.name} secret`
                      : `Custom answer to: ${question.question}`
                  }
                  disabled={props.pending() !== undefined}
                  value={(() => {
                    const current = answers()[index];
                    return current?.kind === "custom" ? current.text : "";
                  })()}
                  onInput={(event) => {
                    const text = event.currentTarget.value;
                    if (text.length === 0) {
                      answer(index, undefined);
                    } else {
                      answer(index, { kind: "custom", text });
                    }
                  }}
                />
                <Show when={question.secret != null}>
                  <button
                    type="button"
                    class={actions.action}
                    disabled={props.pending() !== undefined}
                    onClick={() => answer(index, { kind: "declined" })}
                  >
                    Decline
                  </button>
                </Show>
              </div>
              <Show when={answers()[index]?.kind === "declined"}>
                <div class={styles.declined}>declined</div>
              </Show>
            </fieldset>
          );
        }}
      </For>
      <div class={styles.submitRow}>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending() !== undefined || !complete()}
          onClick={submit}
        >
          {props.pending() !== undefined ? "Answering…" : "Submit answers"}
        </button>
      </div>
    </section>
  );
}

/** The view's props — a `questions` reply feeds `sets`; the caller owns
 *  sending and the badge. */
export interface MayQuestionsProps {
  /** The sets the last `questions` reply listed — blocking first. */
  sets: MayQuestionSet[] | undefined;
  /** The label of a request in flight, if one is. */
  pending: string | undefined;
  /** A refusal or transport error the view pins until a retry. */
  notice: string | undefined;
  /** Back to the May menu. */
  onBack: () => void;
  /** An explicit re-read. */
  onRefresh: () => void;
  /** One set's confirmed submit. */
  onSubmit: (request: string, answers: MayAnswer[]) => void;
}

export default function MayQuestions(props: MayQuestionsProps) {
  // Cards key on the request's opaque identity — a refresh listing the
  // same ids keeps each card (and its half-typed draft) in place; a set
  // that resolved drops its card and its secrets with it.
  const requests = () => props.sets?.map((set) => set.request) ?? [];
  const setFor = (request: string) => () => {
    const found = props.sets?.find((set) => set.request === request);
    // The keyed For drops this card the moment the set is gone — this
    // getter only runs while the card lives.
    return found ?? ({ request, blocking: false, questions: [] } as MayQuestionSet);
  };

  return (
    <div class={styles.view}>
      <div class={styles.head}>
        <button
          type="button"
          class={actions.action}
          aria-label="Back to May actions"
          onClick={props.onBack}
        >
          Back
        </button>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending !== undefined}
          onClick={props.onRefresh}
        >
          Refresh
        </button>
      </div>
      <Show when={props.notice}>
        {(message) => <div class={styles.notice}>{message()}</div>}
      </Show>
      <Show
        when={requests().length > 0}
        fallback={
          <div class={styles.empty}>
            {props.sets === undefined ? "Reading…" : "no questions are waiting"}
          </div>
        }
      >
        <For each={requests()}>
          {(request) => (
            <QuestionCard
              set={setFor(request)}
              pending={() => props.pending}
              onSubmit={props.onSubmit}
            />
          )}
        </For>
      </Show>
    </div>
  );
}
