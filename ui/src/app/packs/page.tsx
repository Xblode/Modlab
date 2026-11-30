import { useState } from "react";
import { deleteMod, installPack, modOtherBranches, uninstallMod, type PackLine } from "../../api";
import { PackLinesTable } from "../../components/Features/Minecraft/PackLinesTable";
import { useMinecraftPacks } from "../../hooks/useMinecraftPacks";
import { Ico } from "../../Ico";

/**
 * Resource packs and shader packs of the active Minecraft instance: the packs
 * ModLab downloaded (installed by itself when their content was recognised, or
 * waiting for « Installer ») merged by the Core with the files really in
 * `resourcepacks/` and `shaderpacks/`. Installer and Désinstaller are the
 * actions here, plus Supprimer in a right-click menu (the Mods list's own
 * action); enabling a pack is not handled: the game chooses its packs.
 */
export default function PacksPage({ loadoutId }: { loadoutId: number | null }) {
  const { lines, error, reload } = useMinecraftPacks(loadoutId);
  const [busyIds, setBusyIds] = useState<ReadonlySet<number>>(new Set());
  const [actionError, setActionError] = useState<string | null>(null);

  async function run(
    line: PackLine,
    action: (modId: number, loadout: number) => Promise<unknown>,
  ) {
    if (line.modId == null || loadoutId == null) return;
    const modId = line.modId;
    setActionError(null);
    setBusyIds((prev) => new Set(prev).add(modId));
    try {
      await action(modId, loadoutId);
    } catch (e) {
      setActionError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusyIds((prev) => {
        const next = new Set(prev);
        next.delete(modId);
        return next;
      });
      reload();
    }
  }

  if (error) {
    return (
      <div className="content">
        <div className="empty">
          <div>
            <Ico name="info" />
            <h3>Packs indisponibles</h3>
            <p>{error}</p>
          </div>
        </div>
      </div>
    );
  }

  return (
    <>
      {actionError ? (
        <div className="content muted" role="alert">
          {actionError}
        </div>
      ) : null}
      <PackLinesTable
        lines={lines}
        busyIds={busyIds}
        onInstall={(line) => void run(line, installPack)}
        onUninstall={(line) => void run(line, uninstallMod)}
        onDelete={(line) => void run(line, deleteMod)}
        otherBranchesOf={(line) =>
          line.modId != null && loadoutId != null
            ? modOtherBranches(line.modId, loadoutId)
            : Promise.resolve([])
        }
      />
    </>
  );
}
