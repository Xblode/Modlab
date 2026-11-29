import { useCallback, useEffect, useState } from "react";
import { getMinecraftPacks, type PackLine } from "../api";

/** Fired on `window` when a pack was installed, uninstalled or sorted: the Packs page reads again. */
export const PACKS_CHANGED = "modlab:packs-changed";

/**
 * The lines of the Packs page (downloaded packs plus the files found in the
 * instance folders, merged by the Core). `null` is "not loaded yet", not
 * "no packs". Read again when the active instance changes or `PACKS_CHANGED`
 * fires.
 */
export function useMinecraftPacks(loadoutId: number | null): {
  lines: PackLine[] | null;
  error: string | null;
  reload: () => void;
} {
  const [lines, setLines] = useState<PackLine[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [tick, setTick] = useState(0);

  const reload = useCallback(() => setTick((t) => t + 1), []);

  useEffect(() => {
    window.addEventListener(PACKS_CHANGED, reload);
    return () => window.removeEventListener(PACKS_CHANGED, reload);
  }, [reload]);

  useEffect(() => {
    let cancelled = false;
    getMinecraftPacks()
      .then((next) => {
        if (!cancelled) {
          setLines(next);
          setError(null);
        }
      })
      .catch((e: unknown) => {
        if (!cancelled) setError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [loadoutId, tick]);

  return { lines, error, reload };
}
