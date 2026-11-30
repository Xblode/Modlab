import { useEffect, useRef, useState } from "react";
import { ConfirmDialog, type PopoverMenuEntry } from "../../ui";

/** The « Supprimer… » entry of a row's right-click menu (Mods list and Packs page). */
export const DELETE_MENU_ITEM: PopoverMenuEntry = {
  id: "delete",
  label: "Supprimer…",
  icon: "trash",
  danger: true,
};

/**
 * The confirmation before Supprimer, shared by the Mods list and the Packs
 * page: same words, and it says where the mod stays when other branches still
 * list it (`otherBranchesOf` is read once the dialog opens).
 */
export function DeleteModDialog({
  name,
  otherBranchesOf,
  onConfirm,
  onClose,
}: {
  name: string;
  otherBranchesOf: () => Promise<string[]>;
  onConfirm: () => void;
  onClose: () => void;
}) {
  /** Where the mod stays; `null` while it is being read. */
  const [elsewhere, setElsewhere] = useState<string[] | null>(null);
  const otherBranchesRef = useRef(otherBranchesOf);
  otherBranchesRef.current = otherBranchesOf;
  useEffect(() => {
    let live = true;
    otherBranchesRef
      .current()
      .then((names) => live && setElsewhere(names))
      .catch(() => live && setElsewhere([]));
    return () => {
      live = false;
    };
  }, []);
  return (
    <ConfirmDialog
      title="Supprimer le mod"
      body={
        elsewhere && elsewhere.length > 0
          ? `« ${name} » sera retiré de cette branche seulement. Il reste dans : ${elsewhere.join(", ")}. Ses fichiers et son archive ne bougent pas.`
          : "Les fichiers installés et l'archive iront dans la corbeille de ModLab. L'archive reste si une autre instance s'en sert."
      }
      confirmLabel="Supprimer"
      danger
      onConfirm={onConfirm}
      onClose={onClose}
    />
  );
}
