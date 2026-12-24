import { Fragment, memo, useCallback, useMemo, useState } from "react";
import { ChevronsUpDown } from "lucide-react";
import { diffStats, inlineRows, sideBySideRows, type DiffLine, type InlineRow, type SideCell, type SideRow } from "./diff-model";
import { chunk, useGradual } from "./gradual";

export type DiffMode = "split" | "inline";

/**
 * Text comparison. Long unchanged regions are folded and can be expanded.
 * The page never scrolls horizontally: split lines wrap, inline scrolls locally.
 */
export function DiffView({ lines, mode = "split", beforeLabel = "Avant", afterLabel = "Après" }: {
  lines: DiffLine[];
  mode?: DiffMode;
  beforeLabel?: string;
  afterLabel?: string;
}) {
  const [expanded, setExpanded] = useState<ReadonlySet<number>>(() => new Set());
  const stats = useMemo(() => diffStats(lines), [lines]);
  const expand = useCallback((id: number) => setExpanded((current) => new Set(current).add(id)), []);

  return (
    <div className={`layrs-diff layrs-diff--${mode}`}>
      {mode === "inline" ? (
        <div className="layrs-diff__summary">
          <span className="layrs-diff__removed">−{stats.removed} ligne{stats.removed === 1 ? "" : "s"} supprimée{stats.removed === 1 ? "" : "s"}</span>
          <span className="layrs-diff__added">+{stats.added} ligne{stats.added === 1 ? "" : "s"} ajoutée{stats.added === 1 ? "" : "s"}</span>
        </div>
      ) : (
        <div className="layrs-diff__heads">
          <div className="layrs-diff__head layrs-diff__head--before">
            <span>{beforeLabel}</span>
            <span className="layrs-diff__removed">−{stats.removed} ligne{stats.removed === 1 ? "" : "s"} supprimée{stats.removed === 1 ? "" : "s"}</span>
          </div>
          <div className="layrs-diff__head layrs-diff__head--after">
            <span>{afterLabel}</span>
            <span className="layrs-diff__added">+{stats.added} ligne{stats.added === 1 ? "" : "s"} ajoutée{stats.added === 1 ? "" : "s"}</span>
          </div>
        </div>
      )}
      <DiffTable key={mode} lines={lines} mode={mode} expanded={expanded} onExpand={expand} />
    </div>
  );
}

function DiffTable({ lines, mode, expanded, onExpand }: { lines: DiffLine[]; mode: DiffMode; expanded: ReadonlySet<number>; onExpand: (id: number) => void }) {
  const chunks = useMemo(() => chunk<InlineRow | SideRow>((mode === "inline" ? inlineRows : sideBySideRows)(lines, 3, expanded)), [lines, mode, expanded]);
  const shown = useGradual(chunks.length);
  return (
    <table className="layrs-diff__table" role="table">
      {chunks.slice(0, shown).map((rows, index) => (
        <Rows key={index} rows={rows} onExpand={onExpand} />
      ))}
    </table>
  );
}

const Rows = memo(function Rows({ rows, onExpand }: { rows: (InlineRow | SideRow)[]; onExpand: (id: number) => void }) {
  // Size of an inline group while the browser skips it.
  const height = rows.reduce((sum, row) => sum + (row.kind === "fold" ? 30 : 22.1), 0);
  const columns = Math.max(...rows.map((row) => ("text" in row ? row.text.length : 0)));
  const size = { containIntrinsicHeight: `auto ${height}px`, containIntrinsicWidth: `auto calc(${columns}ch + 142px)` };
  return (
    <tbody role="rowgroup" style={size}>
      {rows.map((row, index) =>
        row.kind === "fold" ? (
          <FoldRow key={`fold-${row.id}`} hidden={row.hidden} onExpand={() => onExpand(row.id)} />
        ) : (
          <tr key={index} role="row" className={`layrs-diff__row layrs-diff__row--${row.op}`}>
            {"text" in row ? (
              <>
                <td role="cell" className="layrs-diff__number">{row.before ?? ""}</td>
                <td role="cell" className="layrs-diff__number">{row.after ?? ""}</td>
                <td role="cell" className="layrs-diff__code">
                  <span className="layrs-diff__marker" aria-hidden>
                    {row.op === "insert" ? "+" : row.op === "delete" ? "−" : " "}
                  </span>
                  <span className="layrs-visually-hidden">{row.op === "insert" ? "Ajouté : " : row.op === "delete" ? "Supprimé : " : ""}</span>
                  {row.text}
                  {row.noNewline && <span className="layrs-diff__eof"> Sans retour final</span>}
                </td>
              </>
            ) : (
              <>
                <SideCellView cell={row.before} side="before" changed={row.op === "change"} />
                <SideCellView cell={row.after} side="after" changed={row.op === "change"} />
              </>
            )}
          </tr>
        ),
      )}
    </tbody>
  );
});

function SideCellView({ cell, side, changed }: { cell: SideCell | null; side: "before" | "after"; changed: boolean }) {
  if (!cell) {
    return (
      <Fragment>
        <td role="cell" className="layrs-diff__number layrs-diff__empty" />
        <td role="cell" className="layrs-diff__code layrs-diff__empty" />
      </Fragment>
    );
  }
  const tone = changed ? (side === "before" ? "delete" : "insert") : "equal";
  return (
    <Fragment>
      <td role="cell" className={`layrs-diff__number layrs-diff__cell--${tone}`}>{cell.number}</td>
      <td role="cell" className={`layrs-diff__code layrs-diff__cell--${tone}`}>
        {changed && (
          <span className="layrs-diff__marker" aria-hidden>
            {side === "before" ? "−" : "+"}
          </span>
        )}
        {changed && <span className="layrs-visually-hidden">{side === "before" ? "Supprimé : " : "Ajouté : "}</span>}
        {cell.text}
        {cell.noNewline && <span className="layrs-diff__eof"> Sans retour final</span>}
      </td>
    </Fragment>
  );
}

function FoldRow({ hidden, onExpand }: { hidden: number; onExpand: () => void }) {
  return (
    <tr role="row" className="layrs-diff__fold">
      <td role="cell">
        <button type="button" onClick={onExpand}>
          <ChevronsUpDown aria-hidden size={14} />
          Afficher {hidden} ligne{hidden === 1 ? "" : "s"} identique{hidden === 1 ? "" : "s"}
        </button>
      </td>
    </tr>
  );
}
