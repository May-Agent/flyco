import { Index } from "solid-js";

/** One input per argv entry. Joining on spaces loses both quoting and
 * intentional empty arguments during an unrelated edit. */
export default function CommandArguments(props: {
  args: string[];
  disabled: boolean;
  onChange: (args: string[]) => void;
  row: string | undefined;
  field: string | undefined;
  button: string | undefined;
}) {
  return (
    <>
      <Index each={props.args}>
        {(arg, i) => (
          <div class={props.row}>
            <input aria-label={`Argument ${i + 1}`} class={props.field} autocomplete="off"
              spellcheck={false} value={arg()} disabled={props.disabled}
              onInput={(event) => {
                const args = [...props.args];
                args[i] = event.currentTarget.value;
                props.onChange(args);
              }} />
            <button type="button" class={props.button} disabled={props.disabled}
              onClick={() => props.onChange(props.args.filter((_, j) => j !== i))}>
              Remove argument {i + 1}
            </button>
          </div>
        )}
      </Index>
      <button type="button" class={props.button} disabled={props.disabled}
        onClick={() => props.onChange([...props.args, ""])}>Add argument</button>
    </>
  );
}
