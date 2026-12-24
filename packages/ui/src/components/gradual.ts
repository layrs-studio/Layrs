import { startTransition, useEffect, useState } from "react";

/** Groups of rows small enough to render and lay out separately. */
export function chunk<T>(items: T[], size = 100): T[][] {
  const chunks: T[][] = [];
  for (let start = 0; start < items.length; start += size) chunks.push(items.slice(start, start + size));
  return chunks;
}

/**
 * How many of `total` groups of a long view to render: the first screen at
 * once, then all of them in a render that lets input and paint go first.
 * Every group ends up in the page, so find-in-page and assistive tools see it.
 */
export function useGradual(total: number) {
  const [complete, setComplete] = useState(false);
  useEffect(() => {
    if (!complete && total > 1) startTransition(() => setComplete(true));
  }, [complete, total]);
  return complete ? total : 1;
}
