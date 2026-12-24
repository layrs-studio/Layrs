import { useEffect, useReducer } from "react";
import { formatRelativeTime } from "../foundation/format";

/** "il y a 12 minutes", kept current by itself so that the page around it does not have to render. */
export function RelativeTime({ value }: { value: string | number | Date }) {
  const [, refresh] = useReducer((count: number) => count + 1, 0);
  useEffect(() => {
    const age = Math.abs(Date.now() - new Date(value).getTime());
    if (Number.isNaN(age)) return;
    // An older date changes its text less often: seconds, then minutes, then hours.
    const timer = window.setTimeout(refresh, Math.min(Math.max(age / 60, 1000), 3_600_000));
    return () => window.clearTimeout(timer);
  });
  return <>{formatRelativeTime(value)}</>;
}
