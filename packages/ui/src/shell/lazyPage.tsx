import { useEffect, useState, type ComponentType } from "react";
import { Button } from "../components/Button";
import { EmptyState, Loading } from "../components/Feedback";

const waiting = new Set<() => Promise<unknown>>();
const whenIdle = (work: () => void) => (window.requestIdleCallback ? window.requestIdleCallback(work, { timeout: 2000 }) : window.setTimeout(work, 200));

/**
 * Loads the code of the other pages one by one once the first is shown: they
 * open at once, even if the server is updated or unreachable in the meantime.
 * It stops at the first failure: many browsers never ask again for a module
 * they could not download, until the document is reloaded.
 */
export function preloadPages() {
  whenIdle(() => {
    const [load] = waiting;
    if (!load) return;
    waiting.delete(load);
    void load().then(preloadPages, () => undefined);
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
    const [state, setState] = useState<"loading" | "ready" | "failed">(Page ? "ready" : "loading");
    useEffect(() => {
      if (state === "ready") return;
      let alive = true;
      start().then(() => alive && setState("ready"), () => alive && setState("failed"));
      return () => { alive = false; };
    }, []);
    if (Page) return <Page {...props} />;
    return (
      <div className="layrs-page">
        {state === "failed" ? (
          <EmptyState
            title="Cette page n’a pas pu être chargée"
            actions={<Button variant="primary" onClick={() => window.location.reload()}>Recharger Studio</Button>}
          >
            Vérifiez votre connexion, puis rechargez Studio.
          </EmptyState>
        ) : <Loading label="Ouverture de la page…" />}
      </div>
    );
  };
}
