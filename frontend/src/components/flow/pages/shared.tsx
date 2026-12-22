/**
 * The pieces more than one page of the first run is built from.
 *
 * The choice cards carry radio semantics because a choice page asks one
 * question with several answers, and the answer must be visible before
 * `Next` is pressed: a card that navigated on click would be a second
 * primary in disguise.
 */
import { For, Show, type JSX } from "solid-js";
import { ArrowUpRight, Check } from "lucide-solid";
import { cx } from "../../../lib/cx";
import styles from "./pages.module.css";

export interface Choice<K extends string> {
  readonly kind: K;
  readonly title: string;
  /** One line under the title; a linked card says so here. */
  readonly line: string;
  /** A second fact under the line, in its own place rather than joined to it. */
  readonly meta?: string | undefined;
  readonly linked: boolean;
  /** A logomark beside the title; a plain answer such as Yes / No has none. */
  readonly mark?: JSX.Element | undefined;
}

export interface ChoiceCardsProps<K extends string> {
  /** The question, which names the radio group. */
  readonly question: string;
  readonly choices: readonly Choice<K>[];
  readonly value: K | null;
  readonly onChange: (kind: K) => void;
}

/** Selectable cards, one line each, exactly one of which can be chosen. */
export function ChoiceCards<K extends string>(props: ChoiceCardsProps<K>) {
  return (
    <ul class={styles.choices} role="radiogroup" aria-label={props.question}>
      <For each={props.choices}>
        {(choice) => {
          const chosen = () => props.value === choice.kind;
          return (
            <li>
              <button
                type="button"
                role="radio"
                aria-checked={chosen()}
                class={styles.choice}
                onClick={() => props.onChange(choice.kind)}
              >
                <Show when={choice.mark}>
                  {(mark) => <span class={styles.choiceMark}>{mark()}</span>}
                </Show>
                <span class={styles.choiceText}>
                  <span class={styles.choiceTitle}>{choice.title}</span>
                  <span
                    class={cx(
                      styles.choiceLine,
                      choice.linked && styles.choiceLinked,
                    )}
                  >
                    {choice.line}
                  </span>
                  <Show when={choice.meta}>
                    {(meta) => <span class={styles.choiceMeta}>{meta()}</span>}
                  </Show>
                </span>
                <Show when={chosen()}>
                  <Check
                    size={16}
                    aria-hidden="true"
                    class={styles.choiceCheck ?? ""}
                  />
                </Show>
              </button>
            </li>
          );
        }}
      </For>
    </ul>
  );
}

/** A quiet link that opens a vendor's page in a tab of its own. */
export function ExternalLink(props: { href: string; children: JSX.Element }) {
  return (
    <a
      class={styles.link}
      href={props.href}
      target="_blank"
      rel="noreferrer noopener"
    >
      {props.children}
      <ArrowUpRight size={13} aria-hidden="true" />
    </a>
  );
}

/** A quiet link that leads to another page of the flow, or swaps this one. */
export function QuietLink(props: {
  onClick: () => void;
  disabled?: boolean | undefined;
  children: JSX.Element;
}) {
  return (
    <button
      type="button"
      class={styles.link}
      disabled={props.disabled}
      onClick={() => props.onClick()}
    >
      {props.children}
    </button>
  );
}

/** One read-only confirmation row. */
export function ConfirmRow(props: { label: string; value: string }) {
  return (
    <div class={styles.confirmRow}>
      <dt>{props.label}</dt>
      <dd>{props.value}</dd>
    </div>
  );
}

/** The live dot and the sentence naming what is being waited for. */
export function Waiting(props: { children: JSX.Element }) {
  return (
    <p class={styles.waiting} role="status">
      <span class={styles.pulse} aria-hidden="true" />
      {props.children}
    </p>
  );
}

/** Opens a vendor's page in a new tab; returns whether a tab opened. */
export function openInNewTab(url: string): boolean {
  return window.open(url, "_blank", "noopener,noreferrer") !== null;
}
