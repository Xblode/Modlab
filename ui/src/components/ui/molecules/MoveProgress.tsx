import type { CSSProperties } from "react";
import { formatBytes } from "../../../formatBytes";

export type MoveProgressValue = {
  phase: "copy" | "verify" | "database";
  /** Bytes over the whole job: the copy, then the two checks (three passes). */
  done: number;
  total: number;
};

/** Label, bytes done and bytes expected for the pass the move is in. */
function describe({ phase, done, total }: MoveProgressValue) {
  if (phase === "database") return { label: "Écriture de la base", sizes: null, ratio: done > 0 ? 1 : 0 };
  const pass = total / 3;
  if (phase === "copy") {
    return {
      label: "Copie des fichiers",
      sizes: `${formatBytes(done)} sur ${formatBytes(pass)}`,
      ratio: total > 0 ? done / total : 0,
    };
  }
  return {
    label: "Vérification des copies",
    sizes: `${formatBytes(Math.max(0, done - pass))} sur ${formatBytes(pass * 2)}`,
    ratio: total > 0 ? done / total : 0,
  };
}

/**
 * The progress of « Déplacer l'instance » and « Déplacer les données »: the
 * existing `.job` line with its bar. The bar follows the whole job; the text
 * names the pass (copy, check, database) and its bytes.
 */
export function MoveProgress({ progress }: { progress: MoveProgressValue | null }) {
  if (!progress) {
    return (
      <div className="job" role="status">
        <span>Préparation…</span>
        <div className="bar" style={{ "--p": "0%" } as CSSProperties}>
          <i />
        </div>
      </div>
    );
  }
  const { label, sizes, ratio } = describe(progress);
  const percent = Math.min(100, Math.max(0, Math.floor(ratio * 100)));
  return (
    <div className="job" role="status" aria-live="polite">
      <span>{label}</span>
      <span className="muted">{sizes ?? `${percent} %`}</span>
      <div className="bar" style={{ "--p": `${percent}%` } as CSSProperties}>
        <i />
      </div>
    </div>
  );
}
