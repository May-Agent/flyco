/**
 * The May profiles surface in the PWA: the profile list, the selected
 * profile's folders and the live session's own row — organized in
 * place.
 *
 * Selecting a profile re-reads it; it never switches the live
 * session's own profile. Every write names the view's own revision —
 * a refresh or a selection replaces the view and remounts the body, so
 * every armed delete, half-typed field and new-name draft dies with the
 * view it was made under: nothing is re-based onto rows it was not
 * written against. Text commits only on an explicit Save or Enter —
 * blur alone never mutates.
 */
import { Folder } from "lucide-solid";
import { For, Show, createSignal } from "solid-js";
import type {
  MayFolder,
  MayProfileChange,
  MayProfileRow,
  MayProfileView,
  MayWorkspaceRequest,
} from "../api/client";
import actions from "./MayActions.module.css";
import styles from "./MayProfiles.module.css";

/** A delete armed by a first click — the second click executes, the
 *  explicit Cancel abandons. */
interface ConfirmArm {
  kind: "profile" | "folder";
  id: string;
  /** The saved name of the target — rendered beside the confirm. */
  name: string;
}

/** One named text field — commits only on its Save button or Enter,
 *  never on blur. */
function NameField(props: {
  value: string;
  aria: string;
  pending: boolean;
  placeholder?: string | undefined;
  onCommit: (value: string) => void;
  onDisarm?: (() => void) | undefined;
}) {
  const [draft, setDraft] = createSignal(props.value);
  const dirty = () => draft().trim() !== "" && draft().trim() !== props.value;
  const commit = () => {
    if (dirty() && !props.pending) {
      props.onCommit(draft().trim());
    }
  };
  return (
    <>
      <input
        type="text"
        class={styles.field}
        aria-label={props.aria}
        placeholder={props.placeholder}
        value={draft()}
        disabled={props.pending}
        onInput={(event) => {
          setDraft(event.currentTarget.value);
          // Typing is a new intent — an armed delete aimed at the old
          // view is disarmed, never confirmed against a dirty name.
          props.onDisarm?.();
        }}
        onKeyDown={(event) => {
          // IME composition owns Enter — it commits text, not a write.
          if (event.key === "Enter" && !event.isComposing) {
            commit();
          }
        }}
      />
      <Show when={dirty()}>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending}
          onClick={commit}
        >
          Save
        </button>
      </Show>
    </>
  );
}

/** One profile row in the list — a badge row, not an editor. */
function ProfileRow(props: {
  profile: MayProfileRow;
  view: () => MayProfileView;
  pending: boolean;
  onSelect: (id: string) => void;
}) {
  const p = () => props.profile;
  return (
    <button
      type="button"
      class={styles.profile}
      aria-pressed={p().id === props.view().selected}
      disabled={props.pending}
      onClick={() => props.onSelect(p().id)}
    >
      <Show when={p().icon}>
        {(icon) => <span class={styles.icon} aria-hidden="true">{icon()}</span>}
      </Show>
      <span class={styles.profileName}>{p().name}</span>
      <span class={styles.meta}>{p().environment}</span>
      <Show when={p().id === props.view().current}>
        <span class={styles.badge}>current</span>
      </Show>
      <Show when={p().id === props.view().selected}>
        <span class={styles.badge}>viewing</span>
      </Show>
    </button>
  );
}

/** The selected profile's editable card — name, icon, location,
 *  order and delete. A container profile is never a delete target. */
function ProfileCard(props: {
  view: () => MayProfileView;
  pending: boolean;
  confirm: () => ConfirmArm | undefined;
  onConfirm: (arm: ConfirmArm | undefined) => void;
  onEdit: (change: MayProfileChange) => void;
  onDisarm: () => void;
}) {
  const row = () =>
    props.view().profiles.find((profile) => profile.id === props.view().selected);
  return (
    <Show when={row()}>
      {(profile) => (
        <div class={styles.card}>
          <div class={styles.row}>
            <NameField
              value={profile().name}
              aria="Profile name"
              pending={props.pending}
              onDisarm={props.onDisarm}
              onCommit={(name) => props.onEdit({ kind: "rename_profile", name })}
            />
            <span class={styles.meta}>order {profile().sortOrder}</span>
            <button
              type="button"
              class={actions.action}
              aria-label="Decrease profile order"
              disabled={props.pending || profile().sortOrder <= -2147483648}
              onClick={() =>
                props.onEdit({
                  kind: "set_profile_order",
                  order: Math.max(-2147483648, profile().sortOrder - 1),
                })
              }
            >
              −
            </button>
            <button
              type="button"
              class={actions.action}
              aria-label="Increase profile order"
              disabled={props.pending || profile().sortOrder >= 2147483647}
              onClick={() =>
                props.onEdit({
                  kind: "set_profile_order",
                  order: Math.min(2147483647, profile().sortOrder + 1),
                })
              }
            >
              +
            </button>
          </div>
          <div class={styles.row}>
            <NameField
              value={profile().icon ?? ""}
              aria="Profile icon"
              placeholder="no icon"
              pending={props.pending}
              onDisarm={props.onDisarm}
              onCommit={(icon) => props.onEdit({ kind: "set_icon", icon })}
            />
            <label class={styles.check}>
              <input
                type="checkbox"
                checked={profile().locationAware}
                disabled={props.pending}
                onChange={(event) => {
                  event.currentTarget.checked = profile().locationAware;
                  props.onEdit({
                    kind: "set_location_aware",
                    enabled: !profile().locationAware,
                  });
                }}
              />
              location
            </label>
            <Show
              when={
                props.confirm()?.kind === "profile" && props.confirm()?.id === profile().id
              }
              fallback={
                <button
                  type="button"
                  class={actions.action}
                  disabled={
                    props.pending ||
                    profile().id === props.view().current ||
                    profile().slug === "build" ||
                    profile().environment === "container"
                  }
                  onClick={() =>
                    props.onConfirm({
                      kind: "profile",
                      id: profile().id,
                      name: profile().name,
                    })
                  }
                >
                  Delete
                </button>
              }
            >
              <button
                type="button"
                class={actions.action}
                disabled={props.pending}
                onClick={() => {
                  props.onConfirm(undefined);
                  props.onEdit({ kind: "delete_profile" });
                }}
              >
                Confirm {props.confirm()?.name}
              </button>
              <button
                type="button"
                class={actions.action}
                disabled={props.pending}
                onClick={() => props.onConfirm(undefined)}
              >
                Cancel
              </button>
            </Show>
          </div>
        </div>
      )}
    </Show>
  );
}

/** One folder row — name, order and delete. */
function FolderRow(props: {
  folder: MayFolder;
  pending: boolean;
  confirm: () => ConfirmArm | undefined;
  onConfirm: (arm: ConfirmArm | undefined) => void;
  onEdit: (change: MayProfileChange) => void;
  onDisarm: () => void;
}) {
  const folder = () => props.folder;
  return (
    <div class={styles.row}>
      <Folder size={14} aria-hidden="true" />
      <NameField
        value={folder().name}
        aria="Folder name"
        pending={props.pending}
        onDisarm={props.onDisarm}
        onCommit={(name) =>
          props.onEdit({ kind: "rename_folder", folder: folder().id, name })
        }
      />
      <span class={styles.meta}>order {folder().sortOrder}</span>
      <button
        type="button"
        class={actions.action}
        aria-label="Decrease folder order"
        disabled={props.pending || folder().sortOrder <= -2147483648}
        onClick={() =>
          props.onEdit({
            kind: "set_folder_order",
            folder: folder().id,
            order: Math.max(-2147483648, folder().sortOrder - 1),
          })
        }
      >
        −
      </button>
      <button
        type="button"
        class={actions.action}
        aria-label="Increase folder order"
        disabled={props.pending || folder().sortOrder >= 2147483647}
        onClick={() =>
          props.onEdit({
            kind: "set_folder_order",
            folder: folder().id,
            order: Math.min(2147483647, folder().sortOrder + 1),
          })
        }
      >
        +
      </button>
      <Show
        when={props.confirm()?.kind === "folder" && props.confirm()?.id === folder().id}
        fallback={
          <button
            type="button"
            class={actions.action}
            disabled={props.pending}
            onClick={() =>
              props.onConfirm({ kind: "folder", id: folder().id, name: folder().name })
            }
          >
            Delete
          </button>
        }
      >
        <button
          type="button"
          class={actions.action}
          disabled={props.pending}
          onClick={() => {
            props.onConfirm(undefined);
            props.onEdit({ kind: "delete_folder", folder: folder().id });
          }}
        >
          Confirm {props.confirm()?.name}
        </button>
        <button
          type="button"
          class={actions.action}
          disabled={props.pending}
          onClick={() => props.onConfirm(undefined)}
        >
          Cancel
        </button>
      </Show>
    </div>
  );
}

/** The session's own row — title, pin and placement, only while the
 *  session's own profile is selected. */
function SessionCard(props: {
  view: () => MayProfileView;
  pending: boolean;
  onEdit: (change: MayProfileChange) => void;
  onDisarm: () => void;
}) {
  const session = () => props.view().session;
  return (
    <Show when={session()}>
      {(row) => (
        <div class={styles.card}>
          <div class={styles.row}>
            <span class={styles.meta}>this session</span>
            <NameField
              value={row().title ?? ""}
              aria="Session title"
              placeholder="untitled"
              pending={props.pending}
              onDisarm={props.onDisarm}
              onCommit={(title) => props.onEdit({ kind: "rename_session", title })}
            />
          </div>
          <div class={styles.row}>
            <label class={styles.check}>
              <input
                type="checkbox"
                checked={row().pinned}
                disabled={props.pending || row().archived}
                onChange={(event) => {
                  // The loaded view is authoritative until a reply
                  // lands — the DOM stays on the old state, never a
                  // halfway flip a refusal has to undo.
                  event.currentTarget.checked = row().pinned;
                  props.onEdit({
                    kind: "place_session",
                    pinned: !row().pinned,
                    // Unpinning drops the folder in the same write — a
                    // pinned:false + folder pair is refused.
                    folder: row().pinned ? null : (row().folderId ?? null),
                  });
                }}
              />
              pinned
            </label>
            <select
              class={styles.field}
              aria-label="Folder"
              disabled={props.pending || row().archived || !row().pinned}
              value={row().folderId ?? ""}
              onChange={(event) => {
                const next = event.currentTarget.value;
                // Same rule — the view's value holds until the reply.
                event.currentTarget.value = row().folderId ?? "";
                props.onEdit({
                  kind: "place_session",
                  pinned: true,
                  folder: next === "" ? null : next,
                });
              }}
            >
              <option value="">top level</option>
              <For each={props.view().folders}>
                {(folder) => <option value={folder.id}>{folder.name}</option>}
              </For>
            </select>
            <Show when={row().archived}>
              <span class={styles.meta}>archived</span>
            </Show>
          </div>
        </div>
      )}
    </Show>
  );
}

/** The view body — remounted on every fresh view, so each typed draft
 *  and armed confirm lives exactly as long as the view it was typed
 *  under. */
function ViewBody(props: {
  view: () => MayProfileView;
  pending: boolean;
  onSelect: (id: string) => void;
  onEdit: (change: MayProfileChange) => void;
  onCreateProfile: (name: string) => void;
  onCreateFolder: (name: string) => void;
}) {
  const [confirm, setConfirm] = createSignal<ConfirmArm | undefined>();
  const [newName, setNewName] = createSignal("");
  const [newFolder, setNewFolder] = createSignal("");
  const container = () =>
    props.view().profiles.find((p) => p.id === props.view().selected)?.environment
      === "container";
  return (
    <>
      <div class={styles.list} role="group" aria-label="Profiles">
        <For each={props.view().profiles}>
          {(profile) => (
            <ProfileRow
              profile={profile}
              view={props.view}
              pending={props.pending}
              onSelect={props.onSelect}
            />
          )}
        </For>
      </div>
      <div class={styles.row}>
        <input
          type="text"
          class={styles.field}
          aria-label="New profile name"
          placeholder="New profile…"
          value={newName()}
          disabled={props.pending}
          onInput={(event) => {
            setNewName(event.currentTarget.value);
            setConfirm(undefined);
          }}
        />
        <button
          type="button"
          class={actions.action}
          disabled={props.pending || newName().trim() === ""}
          onClick={() => props.onCreateProfile(newName().trim())}
        >
          Create
        </button>
      </div>
      <ProfileCard
        view={props.view}
        pending={props.pending}
        confirm={confirm}
        onConfirm={setConfirm}
        onEdit={props.onEdit}
        onDisarm={() => setConfirm(undefined)}
      />
      <div class={styles.folders}>
        <For each={props.view().folders}>
          {(folder) => (
            <FolderRow
              folder={folder}
              pending={props.pending}
              confirm={confirm}
              onConfirm={setConfirm}
              onEdit={props.onEdit}
              onDisarm={() => setConfirm(undefined)}
            />
          )}
        </For>
        <Show when={!container()}>
          <div class={styles.row}>
            <input
              type="text"
              class={styles.field}
              aria-label="New folder name"
              placeholder="New folder…"
              value={newFolder()}
              disabled={props.pending}
              onInput={(event) => {
                setNewFolder(event.currentTarget.value);
                setConfirm(undefined);
              }}
            />
            <button
              type="button"
              class={actions.action}
              disabled={props.pending || newFolder().trim() === ""}
              onClick={() => props.onCreateFolder(newFolder().trim())}
            >
              Add folder
            </button>
          </div>
        </Show>
      </div>
      <SessionCard
        view={props.view}
        pending={props.pending}
        onEdit={props.onEdit}
        onDisarm={() => setConfirm(undefined)}
      />
    </>
  );
}

interface MayProfilesProps {
  onTool: (request: MayWorkspaceRequest) => void;
  /** The loaded view — undefined while the first read is in flight. */
  view?: MayProfileView | undefined;
  /** A refusal or error line for this surface. */
  notice?: string | undefined;
  /** The in-flight action's label — disables every control. */
  pending: string | undefined;
  /** Back to the action list. */
  onBack: () => void;
  /** An explicit re-read of the selected profile. */
  onRefresh: () => void;
  /** Select a profile for viewing — never switches the live one. */
  onSelect: (id: string) => void;
  /** One write — the caller signs it with the view's revision. */
  onEdit: (change: MayProfileChange) => void;
  /** A new profile under a typed name. */
  onCreateProfile: (name: string) => void;
  /** A new folder under a typed name. */
  onCreateFolder: (name: string) => void;
}

export default function MayProfiles(props: MayProfilesProps) {
  return (
    <div class={styles.view}>
      <div class={styles.head}>
        <button
          type="button"
          class={actions.action}
          aria-label="Back to May actions"
          disabled={props.pending !== undefined}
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
        <Show when={props.view}>
          {(loaded) => (
            <>
              <button
                type="button"
                class={actions.action}
                disabled={props.pending !== undefined}
                onClick={() => props.onTool({ kind: "home_memory" })}
              >
                Home memory
              </button>
              <button
                type="button"
                class={actions.action}
                disabled={props.pending !== undefined}
                onClick={() => props.onTool({ kind: "skills", profile: loaded().selected })}
              >
                Skills
              </button>
              <button type="button" class={actions.action} disabled={props.pending !== undefined}
                onClick={() => props.onTool({ kind: "mcp" })}>
                MCP servers
              </button>
              <button type="button" class={actions.action} disabled={props.pending !== undefined}
                onClick={() => props.onTool({ kind: "acp" })}>
                ACP agents
              </button>
              <button type="button" class={actions.action} disabled={props.pending !== undefined}
                onClick={() => props.onTool({ kind: "settings" })}>
                Settings
              </button>
            </>
          )}
        </Show>
      </div>
      <Show when={props.notice}>
        {(message) => <div class={styles.notice}>{message()}</div>}
      </Show>
      {/* A refused first read leaves `view` empty with no request in
          flight — the notice and Refresh stand alone, never a Loading
          that will never resolve. */}
      <Show
        when={props.view}
        fallback={
          props.pending !== undefined ? (
            <div class={styles.empty}>Loading…</div>
          ) : null
        }
        keyed
      >
        {(view) => (
          <ViewBody
            view={() => view}
            pending={props.pending !== undefined}
            onSelect={props.onSelect}
            onEdit={props.onEdit}
            onCreateProfile={props.onCreateProfile}
            onCreateFolder={props.onCreateFolder}
          />
        )}
      </Show>
    </div>
  );
}
