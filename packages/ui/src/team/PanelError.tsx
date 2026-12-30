import { Button } from "../components/Button";
import { Banner } from "../components/Feedback";

/** Why the last request of a panel failed. `onRetry` reads again a panel that has nothing to show. */
export function PanelError({ error, onRetry }: { error: string; onRetry?: false | (() => unknown) }) {
  if (!error) return null;
  return (
    <Banner tone="danger" actions={onRetry && <Button size="sm" onClick={() => void onRetry()}>Réessayer</Button>}>
      {error}
    </Banner>
  );
}
