import { useRef, useState, type CSSProperties, type ReactNode, type RefObject } from "react";
import { Ico } from "../../../Ico";
import { PopoverMenu, PopoverMenuItem, PopoverMenuSep } from "../../ui";

/** One row in a fact's edit menu (former Pop item shape). */
export type FactMenuItem =
  | "-"
  | {
      label: string;
      sub?: string;
      icon?: string;
      /** Pastille inline (ex. « Installé ») — même chrome que PopoverMenuItem. */
      badge?: string;
      current?: boolean;
      onPick?: () => void;
    };

export type HeaderFactEdit =
  | { mode: "action"; label: string; onClick: () => void }
  | { mode: "menu"; label: string; items: FactMenuItem[] };

export type HeaderFact = {
  id: string;
  icon: string;
  label: string;
  value: ReactNode;
  title?: string;
  /** A read still in flight, or a value the page does not have. */
  muted?: boolean;
  /** The value cell edits this fact. The label stays as it is. */
  edit?: HeaderFactEdit;
};

type Props = {
  name: string;
  facts: readonly HeaderFact[];
  /** When set, a click on the name turns it into an input (Entrée or blur
   * saves, Échap cancels, an empty name is refused). */
  onRename?: (name: string) => void;
  children?: ReactNode;
};

/** The input takes the title's own type so nothing moves when it opens. */
const NAME_INPUT_STYLE: CSSProperties = {
  flex: 1,
  minWidth: 0,
  margin: 0,
  padding: "0 14px 0 0",
  border: 0,
  borderRadius: 0,
  outline: "none",
  background: "transparent",
  color: "inherit",
  font: "inherit",
  lineHeight: "inherit",
  letterSpacing: "inherit",
};

/**
 * Sheet header: the name, then a two-column fact grid. A fact with `edit`
 * makes its value cell a button — same type, a hover fill, a light radius.
 * The page supplies every fact; this component does not invent a stat.
 */
export function PageHero({ name, facts, onRename, children }: Props) {
  const buttonRefs = useRef(new Map<string, HTMLButtonElement>());
  const anchorRef = useRef<HTMLButtonElement | null>(null);
  const [openId, setOpenId] = useState<string | null>(null);
  const openFact = facts.find((fact) => fact.id === openId && fact.edit?.mode === "menu");
  anchorRef.current = openFact ? (buttonRefs.current.get(openFact.id) ?? null) : null;

  const [renaming, setRenaming] = useState(false);
  const [draft, setDraft] = useState(name);
  const [invalid, setInvalid] = useState(false);
  // Enter and Escape unmount the input, which fires a blur: ignore that one.
  const finished = useRef(false);

  function startRename() {
    finished.current = false;
    setInvalid(false);
    setDraft(name);
    setRenaming(true);
  }
  function cancelRename() {
    finished.current = true;
    setRenaming(false);
    setInvalid(false);
  }
  /** Returns whether the editor closed. An empty name keeps it open on Enter. */
  function commitRename(fromBlur: boolean) {
    if (finished.current) return;
    const trimmed = draft.trim();
    if (!trimmed) {
      if (fromBlur) cancelRename();
      else setInvalid(true);
      return;
    }
    finished.current = true;
    setRenaming(false);
    setInvalid(false);
    if (trimmed !== name) onRename?.(trimmed);
  }

  return (
    <header className="ghero">
      <h1>
        {onRename && renaming ? (
          <input
            style={{
              ...NAME_INPUT_STYLE,
              boxShadow: invalid ? "0 1px 0 var(--danger)" : "0 1px 0 var(--sel-line)",
            }}
            autoFocus
            maxLength={100}
            value={draft}
            aria-label="Nom de l’instance"
            aria-invalid={invalid}
            title={invalid ? "Le nom ne peut pas être vide." : undefined}
            onChange={(e) => {
              setDraft(e.target.value);
              setInvalid(false);
            }}
            onFocus={(e) => e.currentTarget.select()}
            onKeyDown={(e) => {
              e.stopPropagation();
              if (e.key === "Enter") {
                e.preventDefault();
                commitRename(false);
              }
              if (e.key === "Escape") {
                e.preventDefault();
                cancelRename();
              }
            }}
            onBlur={() => commitRename(true)}
          />
        ) : onRename ? (
          <span
            className="fade"
            role="button"
            tabIndex={0}
            title="Renommer l’instance"
            style={{ cursor: "text" }}
            onClick={startRename}
            onKeyDown={(e) => {
              if (e.key === "Enter" || e.key === "F2") {
                e.preventDefault();
                startRename();
              }
            }}
          >
            {name}
          </span>
        ) : (
          <span className="fade">{name}</span>
        )}
      </h1>
      {facts.length > 0 ? (
        <dl className="game-facts">
          {facts.map((fact) => (
            <div key={fact.id} className="game-fact" title={fact.title}>
              <dt>
                <Ico name={fact.icon} />
                <span>{fact.label}</span>
              </dt>
              <dd className={fact.muted ? "muted" : undefined}>
                {fact.edit ? (
                  <button
                    type="button"
                    className="game-fact-value"
                    ref={(node) => {
                      if (node) buttonRefs.current.set(fact.id, node);
                      else buttonRefs.current.delete(fact.id);
                    }}
                    aria-label={fact.edit.label}
                    aria-haspopup={fact.edit.mode === "menu" ? "dialog" : undefined}
                    aria-expanded={fact.edit.mode === "menu" ? openId === fact.id : undefined}
                    onClick={() => {
                      if (fact.edit?.mode === "action") {
                        setOpenId(null);
                        fact.edit.onClick();
                        return;
                      }
                      setOpenId((current) => (current === fact.id ? null : fact.id));
                    }}
                  >
                    {fact.value}
                  </button>
                ) : (
                  fact.value
                )}
              </dd>
            </div>
          ))}
        </dl>
      ) : null}
      {openFact?.edit?.mode === "menu" ? (
        <FactMenu
          title={openFact.edit.label}
          anchorRef={anchorRef}
          items={openFact.edit.items}
          onClose={() => setOpenId(null)}
        />
      ) : null}
      {children}
    </header>
  );
}

function FactMenu({
  title,
  anchorRef,
  items,
  onClose,
}: {
  title: string;
  anchorRef: RefObject<HTMLButtonElement | null>;
  items: FactMenuItem[];
  onClose: () => void;
}) {
  return (
    <PopoverMenu chrome="context" title={title} anchorRef={anchorRef} onClose={onClose}>
      {items.map((it, i) =>
        it === "-" ? (
          <PopoverMenuSep key={`sep-${i}`} />
        ) : (
          <PopoverMenuItem
            key={`${i}-${it.label}`}
            icon={it.icon}
            label={it.label}
            sub={it.sub}
            badge={it.badge}
            current={it.current}
            onPick={() => {
              onClose();
              it.onPick?.();
            }}
          />
        ),
      )}
    </PopoverMenu>
  );
}
