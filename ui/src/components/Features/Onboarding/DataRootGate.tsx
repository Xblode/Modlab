import { useEffect, useState, type ReactNode } from "react";
import {
  confirmDataRoot,
  dataRootStatus,
  describeDataRoot,
  pickPath,
  startupNotice,
  type DataRootChoice,
} from "../../../api";
import { formatBytes } from "../../../formatBytes";
import { Button, Dialog, Toast } from "../../ui";

/**
 * Shows the app only once the data folder is known and open. At the very
 * first launch (nothing remembered) it shows the one small dialog that asks
 * where to keep the data; the rest of the app is not mounted, so it asks the
 * host for nothing until the folder is confirmed.
 */
export function DataRootGate({ children }: { children: ReactNode }) {
  const [phase, setPhase] = useState<"loading" | "ask" | "ready">("loading");
  const [choice, setChoice] = useState<DataRootChoice | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    dataRootStatus()
      .then((status) => {
        if (cancelled) return;
        if (status.ready) {
          setPhase("ready");
          return;
        }
        setChoice(status.proposal);
        setError(status.error);
        setPhase("ask");
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setError(e instanceof Error ? e.message : String(e));
        setPhase("ask");
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    if (phase !== "ready") return;
    void startupNotice()
      .then(setNotice)
      .catch(() => setNotice(null));
  }, [phase]);

  if (phase === "loading") return null;
  if (phase === "ready") {
    return (
      <>
        {children}
        {notice ? (
          <Toast icon="alert" style={{ bottom: 80 }}>
            {notice}
          </Toast>
        ) : null}
      </>
    );
  }
  return (
    <DataRootDialog
      choice={choice}
      error={error}
      onChoice={setChoice}
      onConfirmed={() => {
        setError(null);
        setPhase("ready");
      }}
    />
  );
}

function DataRootDialog({
  choice,
  error,
  onChoice,
  onConfirmed,
}: {
  choice: DataRootChoice | null;
  error: string | null;
  onChoice: (next: DataRootChoice) => void;
  onConfirmed: () => void;
}) {
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(error);

  async function change() {
    setMessage(null);
    try {
      const picked = await pickPath("dir", choice?.path ?? null);
      if (!picked) return;
      onChoice(await describeDataRoot(picked));
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e));
    }
  }

  async function confirm() {
    if (!choice) return;
    setBusy(true);
    setMessage(null);
    try {
      await confirmDataRoot(choice.path);
      onConfirmed();
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog
      titleId="data-root-title"
      title="Où ranger les données de ModLab ?"
      role="alertdialog"
      closable={false}
      dismissOnBackdrop={false}
      onClose={() => {}}
      actions={
        <>
          <Button variant="sm-ghost" disabled={busy} onClick={() => void change()}>
            Changer…
          </Button>
          <Button variant="sm" disabled={busy || !choice} onClick={() => void confirm()}>
            {busy ? "Ouverture…" : "Continuer"}
          </Button>
        </>
      }
    >
      {choice ? (
        <>
          {choice.existingData ? (
            <p className="modal-copy">Tes données actuelles sont ici :</p>
          ) : (
            <p className="modal-copy">Dossier proposé :</p>
          )}
          <p className="modal-copy">
            <strong>{choice.path}</strong>
          </p>
          <p className="modal-copy">
            {choice.sizeBytes > 0 ? `Taille actuelle : ${formatBytes(choice.sizeBytes)}. ` : ""}
            {choice.freeBytes != null
              ? `Espace libre sur ce disque : ${formatBytes(choice.freeBytes)}.`
              : ""}
          </p>
        </>
      ) : (
        <p className="modal-copy">
          Aucun disque local n’a été trouvé : choisis un dossier avec « Changer… ».
        </p>
      )}
      <p className="modal-copy">
        Archives, mods installés et base de données y seront rangés.
      </p>
      {message ? <p className="modal-error">{message}</p> : null}
    </Dialog>
  );
}
