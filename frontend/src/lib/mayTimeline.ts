/**
 * The native history a `may_rewound` marker leaves behind.
 *
 * May's own reset removes every row after the rewind's cut; the recorded
 * `may_rewound` event carries only the surviving prompt count, not the
 * rows. This module re-reads them over the session's own action channel —
 * the same `POST /v1/sessions/{id}/may` the History panel uses — so the
 * folded transcript can splice them where the cut's rows stood. Fetched
 * rows never enter the relay's event log.
 */
import { mayAction } from "../api/client";
import { MAX_CATCH_UP_PAGES } from "../api/relay";
import type { MayHistoryEntry } from "../api/client";

/**
 * The rows a `may_rewound` marker says survived, in oldest-first order:
 * the `prompts` user rows the cut kept and every reply under them — all
 * entries strictly before the `(prompts + 1)`-th stored user row.
 *
 * The walk reads the newest page, then each older page `before` names,
 * prepending as it goes, under one revision — a revision that moved is a
 * timeline that moved. The cursor must be a strictly decreasing positive
 * decimal every page (`BigInt`, so a huge row id still compares); the
 * walk stops on any refusal, a `429`, a stalled cursor, or the page cap —
 * never a partial answer, never a retry. `current()` is the caller's
 * liveness: a session switch or a newer marker cancels between pages and
 * answers nothing.
 */
export async function retainedMayHistory(
  id: string,
  prompts: number,
  current: () => boolean,
): Promise<MayHistoryEntry[]> {
  if (prompts === 0 || !current()) {
    return [];
  }
  // Newest-first pages accumulate reversed; one flat() yields
  // oldest-first — no per-page front-splice.
  const chunks: MayHistoryEntry[][] = [];
  let cursor: string | null = null;
  let revision: string | undefined;
  let lastCursor: bigint | undefined;
  for (let pages = 0; ; pages += 1) {
    if (pages >= MAX_CATCH_UP_PAGES) {
      throw new Error("the history paged past the catch-up cap");
    }
    const reply = await mayAction(id, { action: "history", before: cursor });
    if (!current()) {
      return [];
    }
    if (reply.kind !== "history") {
      throw new Error("the history read was refused");
    }
    if (revision === undefined) {
      revision = reply.revision;
    } else if (reply.revision !== revision) {
      throw new Error("the history moved while it was read");
    }
    // The newest page lands first; every older page prepends, so a page
    // whose rows were all withheld still moves the walk.
    chunks.push(reply.entries);
    if (reply.before === null || reply.before === undefined) {
      break;
    }
    if (!/^\d+$/.test(reply.before)) {
      throw new Error("the history's cursor was not a positive decimal");
    }
    const next = BigInt(reply.before);
    if (next <= 0n || (lastCursor !== undefined && next >= lastCursor)) {
      throw new Error("the history paged without a moving cursor");
    }
    lastCursor = next;
    cursor = reply.before;
  }
  const tail = chunks.reverse().flat();
  // The retained slice ends where user row N+1 begins; fewer than N user
  // rows in the whole tail means the marker and the store disagree — the
  // splice must never guess.
  let users = 0;
  let end = tail.length;
  for (let index = 0; index < tail.length; index += 1) {
    if (tail[index]!.kind === "user") {
      users += 1;
      if (users === prompts + 1) {
        end = index;
        break;
      }
    }
  }
  if (users < prompts) {
    throw new Error("the marker and the stored history disagree");
  }
  return tail.slice(0, end);
}
