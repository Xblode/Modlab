import { useCallback, useEffect, useState } from "react";
import {
  deleteUnrecyclableTrash,
  emptyTrash,
  trashPreview,
  type DeleteTrashResult,
  type EmptyTrashResult,
  type TrashItem,
  type TrashPreview,
} from "../../../api";
import { formatBytes } from "../../../formatBytes";
import { Button, ConfirmDialog, Dialog, SettingsRow } from "../../ui";

const NO_ROOM_NOTICE = "Pas assez de place dans la corbeille Windows : vide-la, puis réessaie.";

function countLabel(count: number): string {
  return count === 1 ? "1 élément" : `${count} éléments`;
}

function summaryLabel(preview: TrashPreview | null): string {
  if (!preview) return "Contenu inconnu";
  if (preview.items === 0) return "Vide";
  return `${countLabel(preview.items)}, ${formatBytes(preview.bytes)}`;
}

/** The distinct reasons, in one phrase (« a ; b »). */
function reasonsOf(items: TrashItem[]): string {
  const reasons = new Set<string>();
  for (const item of items) if (item.reason) reasons.add(item.reason);
  return [...reasons].join(" ; ");
}

/** Said before anything is sent: what goes to the Windows bin and what cannot. */
function sendLead(preview: TrashPreview): string {
  const going = preview.goingItems;
  const blocked = preview.blocked;
  const parts: string[] = [];
  if (going > 0) {
    parts.push(
      `${countLabel(going)} (${formatBytes(preview.goingBytes)}) ${going > 1 ? "iront" : "ira"} dans la corbeille Windows. Tu pourras ${going > 1 ? "les" : "le"} récupérer là-bas tant que tu ne l'as pas vidée.`,
    );
  } else {
    parts.push("Aucun élément ne peut aller dans la corbeille Windows.");
  }
  if (blocked.length > 0) {
    const bytes = blocked.reduce((sum, item) => sum + item.bytes, 0);
    const many = blocked.length > 1;
    parts.push(
      `${countLabel(blocked.length)} (${formatBytes(bytes)}) ne ${many ? "peuvent" : "peut"} pas y aller (${reasonsOf(blocked)}). ${many ? "Ils restent" : "Il reste"} dans la corbeille de ModLab, et tu pourras choisir ensuite de ${many ? "les" : "le"} supprimer définitivement.`,
    );
  }
  if (preview.noRoom.length > 0) {
    const many = preview.noRoom.length > 1;
    const bytes = preview.noRoom.reduce((sum, item) => sum + item.bytes, 0);
    parts.push(
      `${countLabel(preview.noRoom.length)} (${formatBytes(bytes)}) ${many ? "n'ont" : "n'a"} pas assez de place dans la corbeille Windows. ${many ? "Ils restent" : "Il reste"} dans la corbeille de ModLab : vide la corbeille Windows, puis réessaie.`,
    );
  }
  if (preview.warnings.length > 0) parts.push(preview.warnings.join(" "));
  return parts.join(" ");
}

/** What `emptyTrash` did, in a few short sentences. */
function emptyNote(result: EmptyTrashResult): string {
  const parts: string[] = [];
  if (result.lost.length > 0) parts.push(lostNotice(result.lost));
  if (result.sent.length > 0) {
    parts.push(`${countLabel(result.sent.length)} envoyé${result.sent.length > 1 ? "s" : ""} à la corbeille Windows.`);
  }
  if (result.tooBig.length > 0) {
    parts.push(
      `${countLabel(result.tooBig.length)} ${result.tooBig.length > 1 ? "sont restés" : "est resté"} dans la corbeille de ModLab : la corbeille Windows ne peut pas ${result.tooBig.length > 1 ? "les" : "le"} recevoir.`,
    );
  }
  if (result.noRoom.length > 0) {
    parts.push(
      `${countLabel(result.noRoom.length)} ${result.noRoom.length > 1 ? "sont restés" : "est resté"} dans la corbeille de ModLab. ${NO_ROOM_NOTICE}`,
    );
  }
  if (result.stayed.length > 0) {
    const why = result.stayed[0]?.reason;
    parts.push(
      `${countLabel(result.stayed.length)} ${result.stayed.length > 1 ? "sont restés" : "est resté"} dans la corbeille de ModLab${why ? ` (${why})` : ""}.`,
    );
  }
  if (result.vanished.length > 0) {
    parts.push(`${countLabel(result.vanished.length)} ${result.vanished.length > 1 ? "avaient" : "avait"} déjà disparu avant l'envoi.`);
  }
  if (result.warnings.length > 0) parts.push(result.warnings.join(" "));
  if (result.journalError) parts.push("Le journal n'a pas pu être écrit.");
  return parts.length > 0 ? parts.join(" ") : "Rien à envoyer.";
}

/** An incident, not a detail: items left the trash without reaching the bin. */
function lostNotice(lost: TrashItem[]): string {
  const names = lost.map((item) => item.name).join(", ");
  return `ATTENTION : ${countLabel(lost.length)} ${lost.length > 1 ? "ont été perdus" : "a été perdu"} pendant l'envoi. Windows ${lost.length > 1 ? "les a supprimés" : "l'a supprimé"} au lieu de ${lost.length > 1 ? "les" : "le"} mettre dans sa corbeille : ${names}. Ce n'est pas récupérable depuis la corbeille Windows ; l'incident est écrit dans le journal.`;
}

function deleteNote(result: DeleteTrashResult): string {
  const parts: string[] = [];
  if (result.lost.length > 0) parts.push(lostNotice(result.lost));
  if (result.deleted.length > 0) {
    parts.push(`${countLabel(result.deleted.length)} supprimé${result.deleted.length > 1 ? "s" : ""} définitivement.`);
  }
  if (result.sent.length > 0) {
    parts.push(`${countLabel(result.sent.length)} envoyé${result.sent.length > 1 ? "s" : ""} à la corbeille Windows, qui pouvait finalement ${result.sent.length > 1 ? "les" : "le"} recevoir.`);
  }
  if (result.kept.length > 0) {
    const why = result.kept[0]?.reason;
    parts.push(`${countLabel(result.kept.length)} ${result.kept.length > 1 ? "sont gardés" : "est gardé"} dans la corbeille de ModLab${why ? ` (${why})` : ""}.`);
  }
  if (result.warnings.length > 0) parts.push(result.warnings.join(" "));
  if (result.journalError) parts.push("Le journal n'a pas pu être écrit.");
  return parts.length > 0 ? parts.join(" ") : "Rien n'a été supprimé.";
}

/**
 * Réglages → Confidentialité → Suppression : la corbeille interne de ModLab.
 *
 * « Vider la corbeille » envoie son contenu dans la corbeille de Windows
 * (récupérable là-bas). La première confirmation dit d'avance ce qui part et ce
 * qui ne peut pas partir (trop gros, plus de place, disque sans corbeille). Un
 * élément que Windows ne peut pas recevoir reste ; il ne peut être supprimé
 * définitivement qu'après la seconde confirmation, à part, qui nomme chaque
 * élément. C'est la seule suppression définitive de l'application (décision du
 * 2026-11-29).
 */
/** What a run did, shown to the person once it is over (never only a note). */
type Report = {
  title: string;
  text: string;
  /** Items that did not go through, with why (at most a few are listed). */
  problems: TrashItem[];
  /** The permanent-deletion question to ask once this report is closed. */
  then: TrashItem[] | null;
};

const MAX_LISTED = 6;

export function TrashRow({ onError }: { onError: (message: string) => void }) {
  const [preview, setPreview] = useState<TrashPreview | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [note, setNote] = useState<string | null>(null);
  // The preview the first confirmation was opened with.
  const [confirmSend, setConfirmSend] = useState<TrashPreview | null>(null);
  const [sending, setSending] = useState(false);
  const [report, setReport] = useState<Report | null>(null);
  const [permanent, setPermanent] = useState<TrashItem[] | null>(null);

  const refresh = useCallback(async (): Promise<TrashPreview | null> => {
    try {
      const next = await trashPreview();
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
    // Read again: what the first confirmation says must be what is true now.
    const fresh = await refresh();
    if (!fresh) return;
    if (fresh.items === 0) {
      onError("La corbeille de ModLab est déjà vide.");
      return;
    }
    setConfirmSend(fresh);
  }

  async function send() {
    setSending(true);
    try {
      // A refusal or an error is thrown here and shown inside the dialog.
      const result = await emptyTrash();
      const text = emptyNote(result);
      setNote(text);
      if (result.lost.length > 0) onError(lostNotice(result.lost));
      setReport({
        title: result.sent.length > 0 ? "Corbeille vidée" : "Rien n'a été envoyé",
        text,
        problems: [...result.lost, ...result.stayed, ...result.noRoom, ...result.tooBig],
        then: result.tooBig.length > 0 ? result.tooBig : null,
      });
      void refresh();
    } finally {
      setSending(false);
    }
  }

  const empty = !preview || preview.items === 0;

  return (
    <>
      <SettingsRow
        title="Corbeille interne"
        desc={
          <>
            {loaded ? summaryLabel(preview) : "Lecture en cours…"}. ModLab ne supprime rien directement : chaque
            suppression passe par cette corbeille. La vider l'envoie dans celle de Windows.
            {note ? <> {note}</> : null}
          </>
        }
        control={
          <Button disabled={empty} onClick={() => void open()}>
            Vider la corbeille
          </Button>
        }
      />
      {confirmSend ? (
        <ConfirmDialog
          title="Vider la corbeille"
          body={
            sending
              ? "Envoi en cours vers la corbeille Windows… Cela peut durer un moment s'il y a beaucoup de fichiers. Laisse ModLab ouvert."
              : sendLead(confirmSend)
          }
          confirmLabel="Vider la corbeille"
          onConfirm={send}
          onClose={() => {
            if (!sending) setConfirmSend(null);
          }}
        />
      ) : null}
      {report ? (
        <Dialog
          titleId="trash-report-title"
          title={report.title}
          role="alertdialog"
          onClose={() => closeReport()}
          actions={
            <Button variant="sm" autoFocus onClick={() => closeReport()}>
              Fermer
            </Button>
          }
        >
          <p className="modal-copy">{report.text}</p>
          {report.problems.length > 0 ? (
            <ul className="vanilla-plan">
              {report.problems.slice(0, MAX_LISTED).map((item) => (
                <li key={item.name}>
                  <span className="vanilla-plan-path">{item.name}</span>
                  <span className="muted">{item.reason ?? formatBytes(item.bytes)}</span>
                </li>
              ))}
              {report.problems.length > MAX_LISTED ? (
                <li>
                  <span className="muted">et {report.problems.length - MAX_LISTED} autre(s)</span>
                </li>
              ) : null}
            </ul>
          ) : null}
        </Dialog>
      ) : null}
      {permanent ? (
        <PermanentDeleteDialog
          items={permanent}
          onClose={() => setPermanent(null)}
          onDone={(result) => {
            const text = deleteNote(result);
            setNote(text);
            if (result.lost.length > 0) onError(lostNotice(result.lost));
            setReport({
              title: result.deleted.length > 0 ? "Suppression terminée" : "Rien n'a été supprimé",
              text,
              problems: [...result.lost, ...result.kept],
              then: null,
            });
            void refresh();
          }}
        />
      ) : null}
    </>
  );

  function closeReport() {
    const next = report?.then ?? null;
    setReport(null);
    // The dedicated question comes after the report, as its own dialog.
    if (next) setPermanent(next);
  }
}

/**
 * La seconde confirmation, à part : les éléments que la corbeille Windows ne
 * peut pas recevoir. Chacun est nommé avec sa taille, le mot « définitivement »
 * est dit, « Annuler » a le focus et il n'y a aucune case « ne plus demander ».
 * Ne pas supprimer est le choix par défaut : les éléments restent dans la
 * corbeille de ModLab.
 */
function PermanentDeleteDialog({
  items,
  onClose,
  onDone,
}: {
  items: TrashItem[];
  onClose: () => void;
  onDone: (result: DeleteTrashResult) => void;
}) {
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const many = items.length > 1;
  const reasons = reasonsOf(items);

  async function remove() {
    setBusy(true);
    setMessage(null);
    try {
      onDone(await deleteUnrecyclableTrash(items.map((item) => item.name)));
      onClose();
    } catch (e) {
      setMessage(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog
      titleId="trash-permanent-title"
      title="Supprimer définitivement ?"
      role="alertdialog"
      onClose={onClose}
      actions={
        <>
          <Button variant="sm" autoFocus onClick={onClose}>
            Annuler
          </Button>
          <Button variant="sm" className="danger" disabled={busy} onClick={() => void remove()}>
            {busy ? "…" : "Supprimer définitivement"}
          </Button>
        </>
      }
    >
      <p className="modal-copy">
        La corbeille Windows ne peut pas recevoir {many ? "ces éléments" : "cet élément"}
        {reasons ? ` (${reasons})` : ""}. {many ? "Ils restent" : "Il reste"} dans la corbeille de ModLab si tu annules.
        Les supprimer est définitif : tu ne pourras pas {many ? "les" : "le"} récupérer.
      </p>
      <ul className="vanilla-plan">
        {items.map((item) => (
          <li key={item.name}>
            <span className="vanilla-plan-path">{item.name}</span>
            <span className="muted">{formatBytes(item.bytes)}</span>
          </li>
        ))}
      </ul>
      {message ? <p className="modal-error">{message}</p> : null}
    </Dialog>
  );
}
