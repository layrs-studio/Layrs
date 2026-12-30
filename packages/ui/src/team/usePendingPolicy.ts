import { useEffect, useRef, useState } from "react";
import { describeError } from "./errors";
import { rememberPolicyUncertain } from "./PolicyChangeDialog";
import type { PolicyPreview } from "./types";

/**
 * The policy change that was sent but whose receipt never came, if any:
 * Desktop keeps its exact preview, to be sent again before a new one.
 */
export function usePendingPolicy(scope: string, recover?: () => Promise<PolicyPreview | null>) {
  const [preview, setPreview] = useState<PolicyPreview | null>(null);
  const [error, setError] = useState("");
  const reading = useRef<{ scope: string; promise: Promise<PolicyPreview | null> } | null>(null);
  useEffect(() => {
    let live = true;
    setPreview(null);
    setError("");
    if (recover) {
      if (reading.current?.scope !== scope) reading.current = { scope, promise: recover() };
      const { promise } = reading.current;
      void promise
        .then(
          (found) => {
            if (!live || !found) return;
            rememberPolicyUncertain(found);
            setPreview(found);
          },
          (cause) => live && setError(describeError(cause, "La demande de politique en attente n’a pas pu être lue.")),
        )
        .finally(() => {
          if (reading.current?.promise === promise) reading.current = null;
        });
    }
    return () => {
      live = false;
    };
  }, [scope]);
  return { preview, error, clear: () => setPreview(null) };
}
