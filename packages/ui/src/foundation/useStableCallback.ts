import { useCallback, useLayoutEffect, useRef } from "react";

/** A callback that never changes identity and always runs the latest `work`: memoised rows can receive it. */
export function useStableCallback<Args extends unknown[], Result>(work: (...args: Args) => Result) {
  const latest = useRef(work);
  useLayoutEffect(() => {
    latest.current = work;
  });
  return useCallback((...args: Args) => latest.current(...args), []);
}
