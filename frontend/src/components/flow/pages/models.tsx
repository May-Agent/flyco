/**
 * The model stage's one list page: every harness-independent subscription
 * flyco can link, with its status.
 *
 * ChatGPT and Grok are vendor rows rather than agents because the account
 * is shared infrastructure: choosing one here only starts its sign-in, and
 * nothing about the choice becomes a task's model or harness.
 */
import { createSignal } from "solid-js";
import Logomark, { OPENAI_MARK, XAI_MARK } from "../../Logomark";
import type { ModelProvider } from "../../../api/client";
import type { PageComponent, Primary } from "../page";
import { ChoiceCards, type Choice } from "./shared";

/** What each vendor's subscription is called in the interface. */
export const MODEL_PRODUCT: Record<ModelProvider, string> = {
  openai: "ChatGPT",
  xai: "Grok",
};

const MODEL_MARK = {
  openai: OPENAI_MARK,
  xai: XAI_MARK,
} as const;

export const Models: PageComponent<{ id: "models" }> = (props) => {
  const [chosen, setChosen] = createSignal<ModelProvider | null>(
    props.state().answers.linkingModel,
  );
  const account = (provider: ModelProvider) => props.state().answers.models[provider];
  const anyLinked = () =>
    props.state().models.some((provider) => account(provider) !== undefined);

  const choices = (): Choice<ModelProvider>[] =>
    props.state().models.map((provider) => {
      const linked = account(provider);
      return {
        kind: provider,
        title: MODEL_PRODUCT[provider],
        line: linked === undefined ? "Not linked" : "Linked",
        meta: linked?.label,
        linked: linked !== undefined,
        mark: <Logomark mark={MODEL_MARK[provider]} size={18} />,
      };
    });

  const primary = (): Primary => {
    const provider = chosen();
    if (provider !== null && account(provider) === undefined) {
      return {
        label: `Link ${MODEL_PRODUCT[provider]}`,
        disabled: null,
        onClick: () => props.advance({ linkingModel: provider }),
      };
    }
    return {
      label: "Next",
      disabled: anyLinked() ? null : "Link at least one model to continue",
      onClick: () => props.advance({ linkingModel: null }),
    };
  };

  return {
    title: "Link the models you use",
    body: (
      <ChoiceCards
        question="Which model do you want to link?"
        choices={choices()}
        value={chosen()}
        onChange={setChosen}
      />
    ),
    primary,
  };
};
