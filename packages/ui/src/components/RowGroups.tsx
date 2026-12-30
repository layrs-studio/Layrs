import { memo, useMemo, type ReactNode } from "react";
import { chunk, useGradual } from "./gradual";

/**
 * The rows of a long list, placed inside its <ul> or <ol>. A group renders
 * again when `row` or its items change identity. When all rows have the same
 * height, `rowHeight` lets the browser lay out and paint a group only near the
 * screen: with another height, a jump to a distant row would miss it. Skipping
 * each row apart would make every frame of a scroll check them all.
 */
export function RowGroups<T>({ items, size = 50, rowHeight, row }: { items: T[]; size?: number; rowHeight?: number; row: (item: T) => ReactNode }) {
  const groups = useMemo(() => chunk(items, size), [items, size]);
  const shown = useGradual(groups.length);
  return <>{groups.slice(0, shown).map((group, index) => <Group key={index} items={group} rowHeight={rowHeight} row={row as (item: unknown) => ReactNode} />)}</>;
}

const Group = memo(function Group({ items, rowHeight, row }: { items: unknown[]; rowHeight?: number; row: (item: unknown) => ReactNode }) {
  return (
    <div role="none" className={rowHeight ? "layrs-rows layrs-rows--skippable" : "layrs-rows"} style={rowHeight ? { containIntrinsicHeight: `auto ${items.length * rowHeight}px` } : undefined}>
      {items.map((item) => row(item))}
    </div>
  );
});
