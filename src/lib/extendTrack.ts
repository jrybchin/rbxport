import type { Backend } from "@/ipc/types";

/** A picker render has no collection ID. Reserve a non-numeric retry key. */
export const PICK_FILE = "extend-file";

/**
 * A render is expensive and survives a refused import. Keep the WAV for the
 * next attempt on the same source track in this library session. An import
 * whose reply was lost can then find the existing track without duplicating it.
 */
export async function extendIntoCollection(
  backend: Pick<Backend, "extendTrack" | "extendFile" | "importPaths" | "confirm">,
  trackId: string,
  pending: Map<string, string>,
  checkWritable: () => void,
) {
  checkWritable();
  let saved = pending.get(trackId);
  if (saved) {
    const retry = await backend.confirm(`Retry importing the saved WAV?\n${saved}`, {
      yes: "Retry import", no: trackId === PICK_FILE ? "Choose file…" : "Render again",
    });
    if (!retry) {
      pending.delete(trackId);
      saved = undefined;
    }
    checkWritable();
  }
  const path = saved ?? await (trackId === PICK_FILE ? backend.extendFile() : backend.extendTrack(trackId));
  if (path === null) return null;
  pending.set(trackId, path);
  checkWritable();
  const report = await backend.importPaths([path]);
  const track = report.tracks[0] ?? report.existing[0];
  if (!track) throw new Error(report.skipped[0] ?? "The extended track was not added to the collection.");
  pending.delete(trackId);
  return { track, report };
}
