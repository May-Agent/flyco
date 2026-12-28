/**
 * The file picks: a folder selection keeps only the paths a dump can
 * touch and one common root, a direct "Database and WAL" selection names
 * exactly those two, and a stray file is an error — never silently
 * dropped.
 */
import { describe, expect, it } from "vitest";
import { selectDirect, selectFromFolder } from "./mayResume";

/** A directory pick's entries, as `webkitRelativePath` presents them. */
function pickOf(entries: [path: string, contents: string][]): File[] {
  return entries.map(([path, contents]) => {
    const file = new File([contents], path.split("/").pop() ?? path);
    Object.defineProperty(file, "webkitRelativePath", { value: path });
    return file;
  });
}

function directPick(names: string[]): File[] {
  return names.map((name) => new File([name], name));
}

describe("a `.may` folder pick", () => {
  it("keeps the db, its WAL and the stored files only", () => {
    const selection = selectFromFolder(
      pickOf([
        [".may/history.db", "db"],
        [".may/history.db-wal", "wal"],
        [".may/sessions/word/files/a.txt", "bytes"],
        [".may/profiles/p1/sessions/other/files/b.bin", "other"],
      ]),
    );
    expect(selection.db.name).toBe("history.db");
    expect(selection.wal?.name).toBe("history.db-wal");
    expect([...selection.files.keys()].sort()).toEqual([
      "profiles/p1/sessions/other/files/b.bin",
      "sessions/word/files/a.txt",
    ]);
  });

  it("ignores the rest of a real store without ever touching it", () => {
    // Config, locks, the shm companion, other metadata — a real `.may`
    // holds all of it, and none of it is even referenced.
    const selection = selectFromFolder(
      pickOf([
        [".may/config.json", "{}"],
        [".may/history.db", "db"],
        [".may/history.db-shm", "shm"],
        [".may/history.db-wal", "wal"],
        [".may/history.db.lock", "lock"],
        [".may/sessions/word/files/a.txt", "bytes"],
        [".may/profiles/p1/state.json", "{}"],
        [".may/nested/dir/thing.tmp", "tmp"],
      ]),
    );
    expect(selection.db.name).toBe("history.db");
    expect(selection.wal?.name).toBe("history.db-wal");
    expect([...selection.files.keys()]).toEqual(["sessions/word/files/a.txt"]);
  });

  it("refuses mixed roots, duplicates and a missing db", () => {
    // One common root across the known files — `.may` from one pick
    // beside a `backup` db is two folders, not one.
    expect(() =>
      selectFromFolder(
        pickOf([
          [".may/history.db", "a"],
          ["backup/history.db-wal", "b"],
        ]),
      ),
    ).toThrow(/one May folder/);
    expect(() =>
      selectFromFolder(
        pickOf([
          [".may/history.db", "a"],
          [".may/history.db-wal", "x"],
          [".may/history.db-wal", "y"],
        ]),
      ),
    ).toThrow(/two WAL files/);
    expect(() =>
      selectFromFolder(
        pickOf([
          [".may/history.db", "a"],
          [".may/sessions/s/files/f.txt", "x"],
          [".may/sessions/s/files/f.txt", "y"],
        ]),
      ),
    ).toThrow(/twice/);
    expect(() =>
      selectFromFolder(pickOf([[".may/sessions/word/files/a.txt", "x"]])),
    ).toThrow(/history\.db/);
  });
});

describe("a direct database pick", () => {
  it("takes history.db plus at most its WAL", () => {
    const withWal = selectDirect(directPick(["history.db", "history.db-wal"]));
    expect(withWal.db.name).toBe("history.db");
    expect(withWal.wal?.name).toBe("history.db-wal");
    const bare = selectDirect(directPick(["history.db"]));
    expect(bare.wal).toBeNull();
    expect(() => selectDirect(directPick(["backup.db"]))).toThrow(/history file/);
    expect(() => selectDirect(directPick(["history.db", "notes.txt"]))).toThrow(/history file/);
    expect(() =>
      selectDirect(directPick(["history.db", "history.db-wal", "history.db-wal"])),
    ).toThrow(/two WAL files/);
  });
});
