import DOMPurify from "dompurify";
import { Download, File, Folder } from "lucide-solid";
import { For, Show, createMemo, createSignal, onCleanup } from "solid-js";
import type { LibraryPage, LibraryRead, MayWorkspaceView } from "../api/client";
import { base64Decode } from "../lib/blobs";
import actions from "./MayActions.module.css";
import styles from "./MayLibrary.module.css";

export const libraryRoot: LibraryPage = { root: "files", path: "", page: 0 };
type Listing = Extract<MayWorkspaceView, { kind: "library" }>;
type Chunk = Extract<MayWorkspaceView, { kind: "file" }>;
type Preview = {
  next: LibraryRead;
  parts: Uint8Array<ArrayBuffer>[];
  decoder: TextDecoder | undefined;
  text: string;
};

function sameRead(a: LibraryRead, b: LibraryRead) {
  return a.name === b.name && a.revision === b.revision && a.offset === b.offset && a.size === b.size
    && a.directory.root === b.directory.root && a.directory.path === b.directory.path
    && a.directory.page === b.directory.page;
}

function bytes(size: number) {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KiB`;
  return `${(size / (1024 * 1024)).toFixed(1)} MiB`;
}

function media(name: string) {
  const types: Record<string, string> = {
    png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif", webp: "image/webp",
    mp3: "audio/mpeg", wav: "audio/wav", ogg: "audio/ogg", mp4: "video/mp4", webm: "video/webm",
  };
  const extension = name.split(".").pop()?.toLowerCase() ?? "";
  return Object.hasOwn(types, extension) ? types[extension] : undefined;
}

function staticHtml(source: string) {
  // A sandbox alone still permits navigating the frame itself. Drop
  // navigation targets and refresh directives before assigning srcdoc.
  const html = DOMPurify.sanitize(source, {
    USE_PROFILES: { html: true },
    FORBID_TAGS: ["meta", "base", "form", "link", "iframe", "object", "embed"],
    FORBID_ATTR: ["href", "action", "formaction", "ping", "srcset", "target"],
  });
  return `<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">${html}`;
}

function FilePreview(props: { file: Preview; pending: boolean; more: () => void }) {
  const complete = () => props.file.next.offset === props.file.next.size;
  const type = () => media(props.file.next.name);
  const url = createMemo(() => {
    if (!complete()) return undefined;
    const value = URL.createObjectURL(new Blob(props.file.parts, { type: type() ?? "application/octet-stream" }));
    onCleanup(() => URL.revokeObjectURL(value));
    return value;
  });
  const text = () => props.file.decoder ? props.file.text : undefined;
  return (
    <>
      <strong class={styles.path}>{props.file.next.name}</strong>
      <div class={styles.bar}>
        <span>{bytes(props.file.next.offset)} / {bytes(props.file.next.size)}</span>
        <Show when={url()} fallback={
          <button type="button" class={actions.action} disabled={props.pending} onClick={props.more}>Load more</button>
        }>
          {(link) => <a class={actions.action} href={link()} download={props.file.next.name}>
            <Download size={14} aria-hidden="true" /> Download
          </a>}
        </Show>
      </div>
      <Show when={complete() && type()?.startsWith("image/")}>
        <img class={styles.media} src={url()} alt={props.file.next.name} />
      </Show>
      <Show when={complete() && type()?.startsWith("audio/")}>
        <audio class={styles.media} controls src={url()} />
      </Show>
      <Show when={complete() && type()?.startsWith("video/")}>
        <video class={styles.media} controls src={url()} />
      </Show>
      <Show when={text() !== undefined} fallback={
        <Show when={!type()}><span class={actions.meta}>Binary file</span></Show>
      }>
        <Show when={complete() && /\.html?$/i.test(props.file.next.name)} fallback={
          <pre class={styles.text}>{text() || (complete() ? "Empty file" : "")}</pre>
        }>
          <iframe class={styles.html} title="Artifact preview" sandbox="" referrerpolicy="no-referrer"
            srcdoc={staticHtml(text() ?? "")} />
        </Show>
      </Show>
    </>
  );
}

export default function MayLibrary(props: {
  listing: Listing | undefined;
  pending: boolean;
  notice: string | undefined;
  onPreview: (open: boolean) => void;
  onBrowse: (directory: LibraryPage) => void;
  onRead: (target: LibraryRead, receive: (chunk: Chunk) => void) => void;
  onBack: () => void;
}) {
  const [preview, setPreview] = createSignal<Preview>();
  const [error, setError] = createSignal<string>();
  const directory = () => props.listing?.directory ?? libraryRoot;
  function browse(page: LibraryPage) {
    setError(undefined);
    props.onBrowse(page);
  }
  function read(target: LibraryRead) {
    setError(undefined);
    props.onRead(target, (chunk) => {
      const data = base64Decode(chunk.bytes);
      if (!sameRead(target, chunk.target) || !data || (data.length === 0 && target.size !== 0)
        || target.offset + data.length > target.size) {
        setError("File changed or incomplete. Refresh and reopen it.");
        return;
      }
      const current = preview() ?? {
        parts: [], text: "", decoder: media(target.name) ? undefined : new TextDecoder("utf-8", { fatal: true }),
      };
      const next = { ...target, offset: target.offset + data.length };
      let { decoder, text } = current;
      if (decoder) {
        try {
          const value = decoder.decode(data, { stream: next.offset < target.size });
          if (value.includes("\0")) decoder = undefined;
          else text += value;
        } catch {
          decoder = undefined;
        }
      }
      props.onPreview(true);
      setPreview({ next, decoder, text: decoder ? text : "", parts: [...current.parts, new Uint8Array(data)] });
    });
  }
  function back() {
    setError(undefined);
    if (preview()) {
      setPreview(undefined);
      props.onPreview(false);
    } else if (directory().path) {
      browse({ ...directory(), path: directory().path.split("/").slice(0, -1).join("/"), page: 0 });
    } else {
      props.onBack();
    }
  }
  return (
    <section class={styles.library} aria-label="Session library" aria-busy={props.pending}>
      <div class={styles.bar}>
        <button type="button" class={actions.action} disabled={props.pending} onClick={back}>Back</button>
        <Show when={props.pending}><span role="status">Loading…</span></Show>
        <Show when={!preview()}>
          <button type="button" class={actions.action} disabled={props.pending} onClick={() => browse(directory())}>
            Refresh
          </button>
        </Show>
      </div>
      <Show when={error() || props.notice}>{(notice) => <div role="alert">{notice()}</div>}</Show>
      <Show when={preview()} fallback={
        <>
          <div class={styles.tabs}>
            <For each={["files", "outputs", "artifacts"] as const}>{(root) =>
              <button type="button" disabled={props.pending} aria-pressed={directory().root === root}
                onClick={() => browse({ ...libraryRoot, root })}>{root[0]!.toUpperCase() + root.slice(1)}</button>
            }</For>
          </div>
          <Show when={directory().path}><strong class={styles.path}>{directory().path}</strong></Show>
          <Show when={props.listing}>{(page) =>
            <>
              <For each={page().entries} fallback={<p class={actions.meta}>No items in this directory</p>}>
                {(entry) =>
                  <button class={styles.entry} type="button" disabled={props.pending} onClick={() => {
                    const current = directory();
                    if (entry.kind === "directory") {
                      browse({ ...current, path: [current.path, entry.name].filter(Boolean).join("/"), page: 0 });
                    } else {
                      read({ directory: current, name: entry.name, size: entry.size, revision: entry.revision, offset: 0 });
                    }
                  }}>
                    {entry.kind === "directory" ? <Folder size={15} aria-hidden="true" /> : <File size={15} aria-hidden="true" />}
                    <span class={styles.path}>{entry.name}</span>
                    {entry.kind === "file" && <span class={actions.meta}>{bytes(entry.size)}</span>}
                  </button>
                }
              </For>
              <Show when={page().more || directory().page > 0}>
                <div class={styles.bar}>
                  <button type="button" class={actions.action} disabled={props.pending || !directory().page}
                    onClick={() => browse({ ...directory(), page: directory().page - 1 })}>Previous</button>
                  <span>Page {directory().page + 1}</span>
                  <button type="button" class={actions.action} disabled={props.pending || !page().more}
                    onClick={() => browse({ ...directory(), page: directory().page + 1 })}>Next</button>
                </div>
              </Show>
            </>
          }</Show>
        </>
      }>
        {(file) => <FilePreview file={file()} pending={props.pending} more={() => read(file().next)} />}
      </Show>
    </section>
  );
}
