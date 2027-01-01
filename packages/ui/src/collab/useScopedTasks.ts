import { useCallback, useEffect, useRef, useState } from "react";

type Work = (alive: () => boolean) => Promise<void>;
type Failure = (error: unknown) => void;

/**
 * Guard shared by the collaboration pages. Every task is bound to the scope
 * (account, server, project) it started in: when the scope changes or the view
 * unmounts, late answers are dropped instead of being rendered. One task per
 * key is alive at a time, without freezing unrelated ones: a new `read` takes
 * the place of the former, a new `run` is refused, which prevents double
 * submissions.
 */
export function useScopedTasks(scope: string) {
  const running = useRef(new Map<string, symbol>());
  const [busy, setBusy] = useState<ReadonlySet<string>>(() => new Set());

  useEffect(() => {
    setBusy(new Set());
    return () => running.current.clear();
  }, [scope]);

  const read = useCallback(async (key: string, work: Work, onError?: Failure) => {
    const task = Symbol(key);
    const alive = () => running.current.get(key) === task;
    running.current.set(key, task);
    setBusy(new Set(running.current.keys()));
    try {
      await work(alive);
      return alive();
    } catch (error) {
      if (alive()) onError?.(error);
      return false;
    } finally {
      if (alive()) {
        running.current.delete(key);
        setBusy(new Set(running.current.keys()));
      }
    }
  }, []);
  const run = useCallback(async (key: string, work: Work, onError?: Failure) => !running.current.has(key) && read(key, work, onError), [read]);

  const isBusy = useCallback((key: string) => busy.has(key), [busy]);
  return { read, run, isBusy };
}
