import { describe, expect, it, vi } from "vitest";

import type { ImportReport } from "@/ipc/types";
import { extendIntoCollection, PICK_FILE } from "./extendTrack";

const path = "C:/Music/Extended/Song (Extended).wav";
const track = { id: "2", title: "Song (Extended).wav" };
const added: ImportReport = { imported: 1, tracks: [track], existing: [], skipped: [] };
const backend = () => ({
  extendTrack: vi.fn(async (_id: string) => path),
  extendFile: vi.fn(async (): Promise<string | null> => path),
  confirm: vi.fn(async () => true),
  commitExtension: vi.fn(async (_ticket: string) => added),
});

describe("extendIntoCollection", () => {
  it("imports only the rendered file and returns the new ID for selection and analysis", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    const result = await extendIntoCollection(b, "1", pending, () => {});
    expect(b.extendTrack).toHaveBeenCalledWith("1", expect.any(Function), false);
    expect(b.commitExtension).toHaveBeenCalledWith(path);
    expect(result).toEqual({ track, report: added });
    expect(pending.size).toBe(0);
  });

  it("respects a write lock both before rendering and before importing", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    const locked = () => { throw new Error("locked"); };
    await expect(extendIntoCollection(b, "1", pending, locked)).rejects.toThrow("locked");
    expect(b.extendTrack).not.toHaveBeenCalled();
    let checks = 0;
    await expect(extendIntoCollection(b, "1", pending, () => {
      if (++checks === 2) locked();
    })).rejects.toThrow("locked");
    expect(b.commitExtension).not.toHaveBeenCalled();
    expect(pending.get("1")).toBe(path);
  });

  it("reuses a saved WAV after a skipped or failed import and accepts a previous successful write", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    b.commitExtension
      .mockResolvedValueOnce({ imported: 0, tracks: [], existing: [], skipped: ["unreadable"] })
      .mockRejectedValueOnce(new Error("interrupted"))
      .mockResolvedValueOnce({ imported: 0, tracks: [], existing: [track], skipped: [] });
    const run = () => extendIntoCollection(b, "1", pending, () => {});
    await expect(run()).rejects.toThrow("unreadable");
    await expect(run()).rejects.toThrow("interrupted");
    const result = await run();
    expect(result?.track).toEqual(track);
    expect(result?.report.tracks).toEqual([]);
    expect(b.extendTrack).toHaveBeenCalledTimes(1);
    expect(b.commitExtension.mock.calls).toEqual([[path], [path], [path]]);
    expect(pending.size).toBe(0);
  });

  it("imports automatic and adjusted exports in order during the same session", async () => {
    const b = backend();
    const editor = async (_id: string, receive: (path: string) => void) => {
      receive(path);
      receive("revision.mp3");
      return null;
    };
    const done = vi.fn();
    const result = await extendIntoCollection({ ...b, extendTrack: editor }, "1", new Map(), () => {}, done);
    expect(result?.track.id).toBe("2");
    expect(b.commitExtension.mock.calls).toEqual([[path], ["revision.mp3"]]);
    expect(done).toHaveBeenCalledTimes(2);
  });

  it("keeps the export when the active library changes while the editor is open", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    let changed = false;
    const editor = async (receive: (path: string) => void) => {
      changed = true;
      receive(path);
      return null;
    };
    await expect(extendIntoCollection({ ...b, extendFile: editor }, PICK_FILE, pending, () => {
      if (changed) throw new Error("changed");
    })).rejects.toThrow("changed");
    expect(b.commitExtension).not.toHaveBeenCalled();
    expect(pending.get(PICK_FILE)).toBe(path);
  });

  it("finishes a cancelled replacement without a pending import", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    const commitExtension = vi.fn(async (_ticket: string) => null);
    const result = await extendIntoCollection({ ...b, commitExtension }, "1", pending, () => {}, undefined, undefined, true);
    expect(b.extendTrack).toHaveBeenCalledWith("1", expect.any(Function), true);
    expect(commitExtension).toHaveBeenCalledWith(path);
    expect(result).toBeNull();
    expect(pending.size).toBe(0);
  });

  it("never retries a failed permanent replacement from a normal import", async () => {
    const b = backend();
    const pending = new Map<string, string>();
    b.commitExtension.mockRejectedValueOnce(new Error("busy"));
    await expect(extendIntoCollection(b, "1", pending, () => {}, undefined, undefined, true)).rejects.toThrow("busy");
    expect(pending.size).toBe(0);
  });

  it("never imports after a render failure", async () => {
    const b = backend();
    b.extendTrack.mockRejectedValueOnce(new Error("failed"));
    const pending = new Map<string, string>();
    await expect(extendIntoCollection(b, "1", pending, () => {})).rejects.toThrow("failed");
    expect(b.commitExtension).not.toHaveBeenCalled();
    expect(pending.size).toBe(0);
  });

  it("cancels an external file picker without an import or a pending file", async () => {
    const b = backend();
    b.extendFile.mockResolvedValueOnce(null);
    const pending = new Map<string, string>();
    expect(await extendIntoCollection(b, PICK_FILE, pending, () => {})).toBeNull();
    expect(b.commitExtension).not.toHaveBeenCalled();
    expect(b.extendTrack).not.toHaveBeenCalled();
    expect(pending.size).toBe(0);
  });

  it("retries only the external render, without a second picker or the original", async () => {
    const b = backend();
    const pending = new Map([["1", "Other.wav"]]);
    const run = () => extendIntoCollection(b, PICK_FILE, pending, () => {});
    b.commitExtension.mockRejectedValueOnce(new Error("locked"));
    await expect(run()).rejects.toThrow("locked");
    await run();
    expect(b.confirm).toHaveBeenCalledTimes(1);
    expect(b.extendFile).toHaveBeenCalledTimes(1);
    expect(b.extendTrack).not.toHaveBeenCalled();
    expect(b.commitExtension.mock.calls).toEqual([[path], [path]]);
    expect([...pending]).toEqual([["1", "Other.wav"]]);
  });

  it("can choose another external file when the previous WAV is unavailable", async () => {
    const b = backend();
    const pending = new Map([[PICK_FILE, "Missing.wav"]]);
    b.confirm.mockResolvedValueOnce(false);
    await extendIntoCollection(b, PICK_FILE, pending, () => {});
    expect(b.extendFile).toHaveBeenCalledTimes(1);
    expect(b.commitExtension).toHaveBeenCalledWith(path);
    expect(pending.size).toBe(0);
  });

  it("can regenerate a missing WAV for a collection track", async () => {
    const b = backend();
    const pending = new Map([["1", "Missing.wav"]]);
    b.confirm.mockResolvedValueOnce(false);
    await extendIntoCollection(b, "1", pending, () => {});
    expect(b.extendTrack).toHaveBeenCalledWith("1", expect.any(Function), false);
    expect(b.commitExtension).toHaveBeenCalledWith(path);
    expect(pending.size).toBe(0);
  });
});
