import { formatPercent } from "./downloadProgress";

/** Bytes unpacked or copied so far for one mod, from `install://progress`. */
export type InstallBytes = {
  done: number;
  total: number;
};

/** What the shell keeps: the latest sample per mod, only while that mod is installing. */
export type LiveInstalls = ReadonlyMap<number, InstallBytes>;

/** Record one sample. Returns the same map when nothing changed (no re-render). */
export function applyInstallProgress(
  live: LiveInstalls,
  modId: number,
  bytes: InstallBytes,
): LiveInstalls {
  const current = live.get(modId);
  if (current && current.done === bytes.done && current.total === bytes.total) return live;
  const next = new Map(live);
  next.set(modId, bytes);
  return next;
}

/** Forget a mod's sample (its install step ended). Same map when it had none. */
export function dropInstallProgress(live: LiveInstalls, modId: number): LiveInstalls {
  if (!live.has(modId)) return live;
  const next = new Map(live);
  next.delete(modId);
  return next;
}

/**
 * The figure shown in the État badge: `42 %`, or null when there is nothing
 * worth showing (no sample, or no total to measure against).
 */
export function formatInstallProgress(bytes: InstallBytes | undefined): string | null {
  return bytes ? formatPercent(bytes.done, bytes.total) : null;
}
