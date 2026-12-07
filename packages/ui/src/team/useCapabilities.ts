import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { SpaceCapabilities, SpaceCapabilityFlags } from "../api/catalog-types";

/**
 * Per-project capability hint (`GET /v3/spaces/:space/capabilities`). It only
 * decides which actions to *offer*; the server rechecks every mutation, and a
 * refusal triggers a refetch. `null` flags mean "unknown": callers fall back
 * to asking the guarded read and interpreting its refusal.
 */
export function useCapabilities(scope: string, load?: () => Promise<SpaceCapabilities>) {
  // The last read that answered, and the scope it answered for: another
  // scope's rights are never shown, even on the render where the scope changes.
  const [answer, setAnswer] = useState<{ scope: string; value: SpaceCapabilities | null } | null>(null);
  const [loading, setLoading] = useState(Boolean(load));
  const generation = useRef(0);
  const loader = useRef(load);
  const scopeRef = useRef(scope);
  // Synced on commit, before the scope effect below: a render React discards
  // must not leave its scope for `reload` to read.
  useLayoutEffect(() => {
    loader.current = load;
    scopeRef.current = scope;
  });

  const reload = useCallback(async () => {
    const current = ++generation.current;
    const requested = scopeRef.current;
    if (!loader.current) {
      setLoading(false);
      setAnswer({ scope: requested, value: null });
      return;
    }
    setLoading(true);
    let value: SpaceCapabilities | null = null;
    try {
      const next = await loader.current();
      value = next.schemaVersion === "layrs.space-capabilities.v1" ? next : null;
    } catch {
      value = null;
    }
    if (current !== generation.current) return;
    setAnswer({ scope: requested, value });
    setLoading(false);
  }, []);

  useEffect(() => {
    void reload();
    return () => {
      generation.current++;
    };
  }, [scope, reload]);

  const value = answer?.scope === scope ? answer.value : null;
  // True until a read for this scope answers. Pages wait on it, not on
  // `loading`: a reload after a change must not unmount them, or a failed read
  // followed by a reload would drop their confirmations and drafts.
  const initialLoad = Boolean(load) && answer?.scope !== scope;
  const flag = useCallback((name: keyof SpaceCapabilityFlags): boolean | null => (value ? value.capabilities[name] === true : null), [value]);
  return { value, flags: value?.capabilities ?? null, flag, loading, initialLoad, reload };
}

export type Capabilities = ReturnType<typeof useCapabilities>;
