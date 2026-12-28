/**
 * The local May history db runs in this worker — the user's own SQLite
 * file is opened on the WASM in-memory filesystem, queried exactly the
 * way the daemon's `read_checkpoint.py` reads it, and never leaves the
 * device as a database. The handling itself lives in
 * `mayResumeHandler.ts` so tests drive it without a `self` stub.
 */
import { createMayResumeHandler } from "./mayResumeHandler";
import type { MayResumeRequest } from "./mayResumeHandler";

export type {
  MayResumeLoad,
  MayResumePayloadRequest,
  MayResumeReply,
  MayResumeRequest,
} from "./mayResumeHandler";

const handle = createMayResumeHandler((reply) => self.postMessage(reply));

self.onmessage = (event: MessageEvent<MayResumeRequest>) => {
  void handle(event.data);
};
