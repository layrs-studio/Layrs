import { useEffect, useReducer, useState, type ComponentType } from "react";
import { Button } from "../components/Button";
import { EmptyState, Loading } from "../components/Feedback";

const waiting = new Set<() => Promise<unknown>>();
const whenIdle = (work: () => void) => (window.requestIdleCallback ? window.requestIdleCallback(work, { timeout: 2000 }) : window.setTimeout(work, 200));

/**
 * Loads the code of the other pages one by one once the first is shown: they
 * open at once, even if the server is updated or unreachable in the meantime.
 */
export function preloadPages() {
  whenIdle(() => {
    const [load] = waiting;
    if (!load) return;
    waiting.delete(load);
    void load().catch(() => undefined).then(preloadPages);
  });
}

/** A page whose code is not part of the first download. */
export function lazyPage<Props extends object>(load: () => Promise<ComponentType<Props>>): ComponentType<Props> {
  let Page: ComponentType<Props> | undefined;
  let loading: Promise<void> | undefined;
  const start = () =>
    (loading ??= load().then(
      (page) => { Page = page; },
      (cause) => { loading = undefined; throw cause; },
    ));
  waiting.add(start);
  return function LazyPage(props) {
    const [attempt, retry] = useReducer((count: number) => count + 1, 0);
    const [state, setState] = useState<"loading" | "ready" | "failed">(Page ? "ready" : "loading");
    useEffect(() => {
      if (state === "ready") return;
      let alive = true;
      setState("loading");
      start().then(() => alive && setState("ready"), () => alive && setState("failed"));
      return () => { alive = false; };
    }, [attempt]);
    if (Page) return <Page {...props} />;
    return (
      <div className="layrs-page">
        {state === "failed" ? (
          <EmptyState
            title="Cette page n’a pas pu être chargée"
            actions={<><Button onClick={() => window.location.reload()}>Recharger Studio</Button><Button variant="primary" onClick={retry}>Réessayer</Button></>}
          >
            Vérifiez votre connexion. Si Studio vient d’être mis à jour, rechargez-le.
          </EmptyState>
        ) : <Loading label="Ouverture de la page…" />}
      </div>
    );
  };
}
