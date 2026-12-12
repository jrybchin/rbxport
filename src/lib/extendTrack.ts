import type { Backend } from "@/ipc/types";

/** A picker render has no collection ID. Reserve a non-numeric retry key. */
export const PICK_FILE = "extend-file";

/**
 * A render is expensive and survives a refused import. Keep the WAV for the
 * next attempt on the same source track in this library session. An import
 * whose reply was lost can then find the existing track without duplicating it.
 */
export async function extendIntoCollection(
  backend: Pick<Backend, "extendTrack" | "extendFile" | "commitExtension" | "confirm">,
  trackId: string,
  pending: Map<string, string>,
  checkWritable: () => void,
  onImported?: (report: import("@/ipc/types").ImportReport, title: string) => Promise<void>,
  onFailure?: (error: unknown) => void,
  replace = false,
  onReload?: (row: import("@/ipc/types").RowDto) => void,
) {
  checkWritable();
  let saved = replace ? undefined : pending.get(trackId);
  if (saved) {
    const retry = await backend.confirm("Retry importing the saved extension?", {
      yes: "Retry import", no: trackId === PICK_FILE ? "Choose file…" : "Render again",
    });
    if (!retry) {
      pending.delete(trackId);
      saved = undefined;
    }
    checkWritable();
  }
  // One editor can emit multiple revisions. Serialize writes, checking the
  // original library epoch and write permissions again on every export.
  async function add(path: string) {
    if (replace) pending.delete(trackId);
    else pending.set(trackId, path);
    checkWritable();
    const report = replace && onReload
      ? await backend.commitExtension(path, onReload)
      : await backend.commitExtension(path);
    if (!report) { pending.delete(trackId); return null; }
    const track = report.tracks[0] ?? report.existing[0];
    if (!track) throw new Error(report.skipped[0] ?? "The extended track was not added to the collection.");
    pending.delete(trackId);
    await onImported?.(report, track.title);
    return { track, report };
  }
  if (saved) return add(saved);
  let writes = Promise.resolve();
  let latest: Awaited<ReturnType<typeof add>> | null = null;
  let lastError: unknown;
  const receive = (path: string) => {
    writes = writes.then(async () => {
      try {
        latest = await add(path);
        lastError = undefined;
      } catch (error) {
        lastError = error;
        onFailure?.(error);
      }
    });
  };
  let path;
  try {
    path = await (trackId === PICK_FILE ? backend.extendFile(receive, replace) : backend.extendTrack(trackId, receive, replace));
  } finally {
    await writes;
  }
  if (lastError) throw lastError;
  return path === null ? latest : add(path);
}
