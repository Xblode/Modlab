import { Ico } from "../../../Ico";
import type { PackLine } from "../../../api";
import { Checkbox } from "../../ui";

/**
 * Pack icon (as wide as the Mods table's drag column, but nothing to drag),
 * checkbox, name, state (right-aligned), one action.
 */
const COLS = "20px 28px minmax(200px, 1fr) 128px 120px";

type Group = { title: string; icon: string; lines: PackLine[]; emptyHint: string };

function groupsOf(lines: PackLine[]): Group[] {
  const all: Group[] = [
    {
      title: "Resource packs",
      icon: "image",
      lines: lines.filter((l) => l.kind === "resource"),
      emptyHint: "Rien dans resourcepacks/",
    },
    {
      title: "Shader packs",
      icon: "sparkle",
      lines: lines.filter((l) => l.kind === "shader"),
      emptyHint: "Rien dans shaderpacks/",
    },
    {
      title: "À installer",
      icon: "box",
      lines: lines.filter((l) => l.kind === null && !l.installed),
      emptyHint: "",
    },
    {
      title: "Autres",
      icon: "box",
      lines: lines.filter((l) => l.kind === null && l.installed),
      emptyHint: "",
    },
  ];
  // The two folders always show; the other groups only when they hold something.
  return all.filter((group, index) => index < 2 || group.lines.length > 0);
}

/**
 * The Packs page: packs ModLab downloaded (installed, or waiting for
 * « Installer ») and the files found in the instance folders, one line per
 * file. A file put there by hand has no action: it is not ModLab's.
 */
export function PackLinesTable({
  lines,
  busyIds,
  onInstall,
  onUninstall,
}: {
  lines: PackLine[] | null;
  busyIds: ReadonlySet<number>;
  onInstall: (line: PackLine) => void;
  onUninstall: (line: PackLine) => void;
}) {
  if (lines === null) {
    return (
      <div className="content">
        <div className="empty">
          <div>
            <h3>Lecture des packs…</h3>
          </div>
        </div>
      </div>
    );
  }
  if (lines.length === 0) {
    return (
      <div className="content">
        <div className="empty">
          <div>
            <Ico name="image" />
            <h3>Aucun pack</h3>
            <p>Ni dans resourcepacks/, ni dans shaderpacks/, ni téléchargé.</p>
          </div>
        </div>
      </div>
    );
  }
  return (
    <div className="content" style={{ overflow: "auto" }}>
      <div className="grid pack-folder-grid" style={{ display: "block", minWidth: 560 }}>
        <div
          className="gh"
          style={{
            display: "grid",
            gridTemplateColumns: COLS,
            position: "sticky",
            top: 0,
            zIndex: 2,
            background: "var(--c2)",
          }}
        >
          <div />
          <div />
          <div>Nom</div>
          <div className="end">Statut</div>
          <div className="end"> </div>
        </div>
        {groupsOf(lines).map((group) => (
          <GroupBlock
            key={group.title}
            group={group}
            busyIds={busyIds}
            onInstall={onInstall}
            onUninstall={onUninstall}
          />
        ))}
      </div>
    </div>
  );
}

function GroupBlock({
  group,
  busyIds,
  onInstall,
  onUninstall,
}: {
  group: Group;
  busyIds: ReadonlySet<number>;
  onInstall: (line: PackLine) => void;
  onUninstall: (line: PackLine) => void;
}) {
  return (
    <>
      <div className="sep" style={{ display: "grid", gridTemplateColumns: COLS }}>
        <div style={{ gridColumn: "1 / -1" }}>
          <Ico name={group.icon} />
          {group.title}
          <span className="cnt"> ({group.lines.length})</span>
        </div>
      </div>
      {group.lines.length === 0 ? (
        <div className="row" style={{ display: "grid", gridTemplateColumns: COLS }}>
          <div />
          <div />
          <div className="nm" style={{ gridColumn: "3 / -1" }}>
            <span className="t">{group.emptyHint}</span>
          </div>
        </div>
      ) : (
        group.lines.map((line) => {
          const busy = line.modId != null && busyIds.has(line.modId);
          return (
            <div
              key={`${group.title}-${line.modId ?? "file"}-${line.name}`}
              className="row"
              style={{ display: "grid", gridTemplateColumns: COLS }}
            >
              <div className="pack-ico" aria-hidden="true">
                <Ico name={group.icon} className="sm" />
              </div>
              <div className="num" data-tip={line.modId == null ? "Posé à la main" : undefined}>
                <Checkbox
                  variant="mod"
                  checked={line.installed}
                  disabled={line.modId == null || busy}
                  aria-label={line.name}
                  title={
                    line.modId == null
                      ? "Posé à la main"
                      : line.installed
                        ? "Retirer de l’instance : le pack revient à l’archive"
                        : "Installer dans cette instance"
                  }
                  onToggle={() => (line.installed ? onUninstall(line) : onInstall(line))}
                  stopPropagation
                />
              </div>
              <div className="nm">
                <span className="t">{line.name}</span>
              </div>
              <div className="src end">
                {line.modId == null ? "Sur disque" : line.installed ? "Installé" : "Archive"}
              </div>
              <div className="end"></div>
            </div>
          );
        })
      )}
    </>
  );
}
