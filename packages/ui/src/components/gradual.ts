import { startTransition, useEffect, useState } from "react";

/** Groups of rows small enough to render and lay out separately. */
export function chunk<T>(items: T[], size = 100): T[][] {
  const chunks: T[][] = [];
  for (let start = 0; start < items.length; start += size) chunks.push(items.slice(start, start + size));
  return chunks;
}

/**
 * How many of `total` groups of a long view to render: the first screen at
 * once, then ten more at a time in renders that let input and paint go first,
 * so that no layout is long. Every group ends up in the page, so find-in-page
 * and assistive tools see it.
 */
export function useGradual(total: number) {
  const [shown, setShown] = useState(1);
  useEffect(() => {
    if (shown < total) startTransition(() => setShown(shown + 10));
  }, [shown, total]);
  return Math.min(shown, total);
}
