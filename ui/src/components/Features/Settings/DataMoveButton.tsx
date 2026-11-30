import { useRef, useState } from "react";
import {
  dataMovePreview,
  dataMoveRun,
  onDataMoveProgress,
  pickPath,
  type DataMoveProgress,
} from "../../../api";
import { Button, ConfirmDialog, Dialog, MoveProgress } from "../../ui";

/** The sentence asked (or the refusal read) in the confirmation. */
type Ask = {
  kind: "ask" | "refused" | "error";
  body: string;
  destination: string;
};

/**
 * Réglages → Données → « Déplacer les données… ».
 *
 * Folder picker, then the dry run is shown in the confirmation (size with the
 * internal trash, same disk or not, free room, links, the restart and the
 * Windows bin). « Déplacer » covers the whole window with a blocking dialog
 * and its progress: the database is unavailable during the copy, nothing else
 * may be clicked. On success the host restarts the app by itself and the
 * overlay stays up until then; the old folder goes to the Windows bin at that
 * next start. A refusal or an error is shown in the confirmation.
 */
export function DataMoveButton() {
  const [ask, setAsk] = useState<Ask | null>(null);
  const [progress, setProgress] = useState<DataMoveProgress | null>(null);
  // "running": the copy is on; "restarting": it went through, the app restarts.
  const [overlay, setOverlay] = useState<"running" | "restarting" | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const running = useRef(false);

  async function pick() {
    try {
      const picked = await pickPath("dir", null);
      if (!picked) return;
      const preview = await dataMovePreview(picked);
      setAsk(
        preview.refusal
          ? { kind: "refused", body: preview.refusal, destination: picked }
          : { kind: "ask", body: preview.report, destination: picked },
      );
    } catch (error) {
      setAsk({
        kind: "error",
        body: error instanceof Error ? error.message : String(error),
        destination: "",
      });
    }
  }

  async function run(destination: string) {
    running.current = true;
    setProgress(null);
    setOverlay("running");
    const unlisten = await onDataMoveProgress(setProgress);
    try {
      const result = await dataMoveRun(destination);
      // The host restarts the app in a moment: the overlay stays up.
      setDone(result.message);
      setOverlay("restarting");
    } catch (error) {
      // Back to the confirmation, which shows the error.
      running.current = false;
      setOverlay(null);
      throw error;
    } finally {
      unlisten();
    }
  }

  return (
    <>
      <Button onClick={() => void pick()}>Déplacer les données…</Button>
      {ask ? (
        <ConfirmDialog
          title="Déplacer les données"
          body={ask.body}
          confirmLabel={
            ask.kind === "ask"
              ? "Déplacer"
              : ask.kind === "refused"
                ? "Choisir un autre dossier"
                : "Fermer"
          }
          onConfirm={async () => {
            if (ask.kind === "ask") {
              await run(ask.destination);
            } else if (ask.kind === "refused") {
              window.setTimeout(() => void pick(), 0);
            }
          }}
          onClose={() => {
            if (!running.current) setAsk(null);
          }}
        />
      ) : null}
      {overlay ? (
        <Dialog
          titleId="data-move-title"
          title="Déplacement des données"
          role="alertdialog"
          closable={false}
          dismissOnBackdrop={false}
          onClose={() => {}}
        >
          {overlay === "running" ? (
            <>
              <p className="modal-copy">
                La base est indisponible pendant la copie : ne ferme pas ModLab et n'utilise rien
                d'autre. L'ancien dossier est gardé jusqu'à la fin.
              </p>
              <MoveProgress progress={progress} />
            </>
          ) : (
            <p className="modal-copy">{done ?? "ModLab se relance…"}</p>
          )}
        </Dialog>
      ) : null}
    </>
  );
}
