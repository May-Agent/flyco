/**
 * `retainedMayHistory` — the paged read a `may_rewound` marker owes.
 *
 * Pages are canned `MayReply::History` answers behind the global `fetch`
 * stub; the walk is judged by what it asked for and what it returned —
 * the exact `before` chain, the one revision, and the slice the marker's
 * count names.
 */
import { describe, expect, it, vi } from "vitest";
import { retainedMayHistory } from "./mayTimeline";
import type { MayHistoryEntry } from "../api/client";

function page(
  entries: MayHistoryEntry[],
  before: string | null,
  revision = "r1",
): Response {
  return new Response(
    JSON.stringify({
      kind: "history",
      entries,
      before,
      archived: false,
      revision,
    }),
    { status: 200, headers: { "content-type": "application/json" } },
  );
}

function user(id: string, text: string, attachments: string[] = []): MayHistoryEntry {
  return { kind: "user", id, text, attachments };
}

function assistant(id: string, text: string): MayHistoryEntry {
  return { kind: "assistant", id, text };
}

const LIVE = () => true;

describe("retainedMayHistory", () => {
  it("walks back under one revision and slices before user N+1", async () => {
    // `before` on a page is its own oldest raw row — withheld rows
    // count, so the boundary is a row id, never a step count.
    vi.mocked(fetch)
      .mockResolvedValueOnce(
        page([user("6", "third"), assistant("7", "last reply")], "6"),
      )
      .mockResolvedValueOnce(
        page(
          [user("3", "first"), assistant("4", "two"), assistant("5", "more")],
          "3",
        ),
      )
      .mockResolvedValueOnce(page([user("1", "first"), assistant("2", "one")], null));

    const entries = await retainedMayHistory("s1", 2, LIVE);

    expect(entries.map((entry) => entry.id)).toEqual(["1", "2", "3", "4", "5"]);
    const calls = vi.mocked(fetch).mock.calls;
    expect(calls).toHaveLength(3);
    const body = (index: number) =>
      JSON.parse(String(calls[index]![1]?.body)) as { before: string | null };
    expect(body(0).before).toBeNull();
    expect(body(1).before).toBe("6");
    expect(body(2).before).toBe("3");
  });

  it("keeps the replies after the last kept prompt when no user N+1 exists", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(
      page([user("1", "only"), assistant("2", "its reply")], null),
    );
    const entries = await retainedMayHistory("s1", 1, LIVE);
    expect(entries).toHaveLength(2);
  });

  it("answers nothing and never asks for a rewind to zero", async () => {
    const entries = await retainedMayHistory("s1", 0, LIVE);
    expect(entries).toEqual([]);
    expect(vi.mocked(fetch)).not.toHaveBeenCalled();
  });

  it("stops the walk when the revision moves", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(page([user("5", "a")], "3", "r1"))
      .mockResolvedValueOnce(page([user("2", "b")], null, "r2"));
    await expect(retainedMayHistory("s1", 1, LIVE)).rejects.toThrow(/moved/);
  });

  it("stops on a cursor that is not a positive decimal", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(page([user("5", "a")], "abc"));
    await expect(retainedMayHistory("s1", 1, LIVE)).rejects.toThrow(
      /positive decimal/,
    );
  });

  it("stops on a cursor that does not decrease", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(page([user("5", "a")], "4"))
      .mockResolvedValueOnce(page([user("3", "b")], "4"));
    await expect(retainedMayHistory("s1", 1, LIVE)).rejects.toThrow(/moving/);
  });

  it("refuses fewer user rows than the marker names", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(page([user("1", "only")], null));
    await expect(retainedMayHistory("s1", 2, LIVE)).rejects.toThrow(/disagree/);
  });

  it("advances through a page whose rows were all withheld", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(page([user("3", "newest")], "2"))
      .mockResolvedValueOnce(page([], "1"))
      .mockResolvedValueOnce(page([user("1", "first")], null));
    const entries = await retainedMayHistory("s1", 2, LIVE);
    expect(entries).toHaveLength(2);
  });

  it("keeps walking with a huge decimal cursor", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(page([user("3", "newest")], "99999999999999999999"))
      .mockResolvedValueOnce(page([user("1", "first")], null));
    const entries = await retainedMayHistory("s1", 2, LIVE);
    expect(entries).toHaveLength(2);
  });

  it("answers nothing when the session changed mid-walk", async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(page([user("5", "a")], "3"))
      .mockResolvedValueOnce(page([user("2", "b")], null));
    let still = true;
    const pending = retainedMayHistory("s1", 1, () => still);
    still = false;
    const entries = await pending;
    expect(entries).toEqual([]);
  });

  it("surfaces a refused read rather than a partial answer", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(
      new Response(JSON.stringify({ kind: "refused", text: "no" }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    );
    await expect(retainedMayHistory("s1", 1, LIVE)).rejects.toThrow(/refused/);
  });
});
