import { useCallback, useEffect, useState } from "react";
import {
  freeSpacePreview,
  freeSpaceRun,
  type FreeSpacePreview,
  type FreeSpaceResult,
} from "../../../api";
import { formatBytes } from "../../../formatBytes";
import { Button, ConfirmDialog, Dialog, SettingsRow } from "../../ui";

function archivesLabel(count: number): string {
  return count === 1 ? "1 archive" : `${count} archives`;
}

function previewLabel(preview: FreeSpacePreview | null): string {
  if (!preview) return "Lecture en cours…";
  if (preview.items.length === 0) return "Rien à libérer pour l'instant";
  return `${archivesLabel(preview.items.length)}, ${formatBytes(preview.bytes)} récupérables`;
}

/** The sentence asked before anything moves. */
function confirmText(preview: FreeSpacePreview): string {
  const count = preview.items.length;
  return `${archivesLabel(count)} (${formatBytes(preview.bytes)}) ${count === 1 ? "va" : "vont"} dans la corbeille de ModLab. Pour désinstaller ${count === 1 ? "ce mod" : "ces mods"} plus tard, il faudra ${count === 1 ? "la" : "les"} retélécharger.`;
}

/** What a run did, in a few short sentences. */
function resultText(result: FreeSpaceResult): string {
  const parts: string[] = [];
  if (result.freed.length > 0) {
    parts.push(
      `${archivesLabel(result.freed.length)} (${formatBytes(result.freedBytes)}) ${result.freed.length === 1 ? "est partie" : "sont parties"} dans la corbeille de ModLab. Les mods installés fonctionnent comme avant.`,
    );
  }
  if (result.skipped.length > 0) {
    parts.push(
      `${archivesLabel(result.skipped.length)} ${result.skipped.length === 1 ? "n'était" : "n'étaient"} plus concernée${result.skipped.length === 1 ? "" : "s"} (un mod a été désinstallé entre-temps) : rien n'a bougé.`,
    );
  }
  if (result.failed.length > 0) {
    parts.push(
      `${archivesLabel(result.failed.length)} n'${result.failed.length === 1 ? "a" : "ont"} pas pu être déplacée${result.failed.length === 1 ? "" : "s"} : ${result.failed.length === 1 ? "elle est restée" : "elles sont restées"} à leur place.`,
    );
  }
  if (result.journalError) parts.push("Le journal n'a pas pu être écrit.");
  return parts.length > 0 ? parts.join(" ") : "Rien n'a été déplacé.";
}

const MAX_LISTED = 6;

/**
 * Réglages → Confidentialité → Suppression : « Libérer de l'espace ».
 *
 * Met à la corbeille interne de ModLab les archives dont tous les mods sont déjà
 * installés, pour un jeu qui extrait ses archives (Skyrim). Rien n'est supprimé :
 * « Retélécharger » les ramène tant qu'elles sont dans la corbeille. L'aperçu
 * (« N archives, X Go ») précède une confirmation qui dit la conséquence :
 * désinstaller un de ces mods obligera à retélécharger son archive.
 */
export function FreeSpaceRow({ onError }: { onError: (message: string) => void }) {
  const [preview, setPreview] = useState<FreeSpacePreview | null>(null);
  const [loaded, setLoaded] = useState(false);
  // The preview the confirmation was opened with: its ids are what gets moved.
  const [confirm, setConfirm] = useState<FreeSpacePreview | null>(null);
  const [running, setRunning] = useState(false);
  const [result, setResult] = useState<FreeSpaceResult | null>(null);

  const refresh = useCallback(async (): Promise<FreeSpacePreview | null> => {
    try {
      const next = await freeSpacePreview();
      setPreview(next);
      return next;
    } catch (e) {
      onError(e instanceof Error ? e.message : String(e));
      return null;
    } finally {
      setLoaded(true);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  async function open() {
    // Read again: what the confirmation says must be what is true now.
    const fresh = await refresh();
    if (!fresh) return;
    if (fresh.items.length === 0) {
      onError("Rien à libérer : aucune archive n'est entièrement installée.");
      return;
    }
    setConfirm(fresh);
  }

  async function run() {
    if (!confirm) return;
    setRunning(true);
    try {
      // A refusal or an error is thrown here and shown inside the dialog.
      const done = await freeSpaceRun(confirm.items.map((item) => item.archiveId));
      setResult(done);
      void refresh();
    } finally {
      setRunning(false);
    }
  }

  const nothing = loaded && (!preview || preview.items.length === 0);

  return (
    <>
      <SettingsRow
        title="Libérer de l'espace"
        desc={
          <>
            {loaded ? previewLabel(preview) : "Lecture en cours…"}. Les archives des mods Skyrim déjà installés
            vont dans la corbeille de ModLab ; les mods continuent de fonctionner. Pour en désinstaller un
            ensuite, il faudra retélécharger son archive.
          </>
        }
        control={
          <Button disabled={nothing} onClick={() => void open()}>
            Libérer de l'espace
          </Button>
        }
      />
      {confirm ? (
        <ConfirmDialog
          title="Libérer de l'espace"
          body={
            running
              ? "Déplacement en cours vers la corbeille de ModLab… Laisse ModLab ouvert."
              : confirmText(confirm)
          }
          confirmLabel="Libérer"
          onConfirm={run}
          onClose={() => {
            if (!running) setConfirm(null);
          }}
        />
      ) : null}
      {result ? (
        <Dialog
          titleId="free-space-report-title"
          title={result.freed.length > 0 ? "Espace libéré" : "Rien n'a été déplacé"}
          role="alertdialog"
          onClose={() => setResult(null)}
          actions={
            <Button variant="sm" autoFocus onClick={() => setResult(null)}>
              Fermer
            </Button>
          }
        >
          <p className="modal-copy">{resultText(result)}</p>
          {result.failed.length > 0 ? (
            <ul className="vanilla-plan">
              {result.failed.slice(0, MAX_LISTED).map((item) => (
                <li key={item.archiveId}>
                  <span className="vanilla-plan-path">{item.fileName}</span>
                  <span className="muted">{item.reason}</span>
                </li>
              ))}
              {result.failed.length > MAX_LISTED ? (
                <li>
                  <span className="muted">et {result.failed.length - MAX_LISTED} autre(s)</span>
                </li>
              ) : null}
            </ul>
          ) : null}
        </Dialog>
      ) : null}
    </>
  );
}
