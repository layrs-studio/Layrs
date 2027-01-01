import { useEffect, useLayoutEffect, useState, type KeyboardEvent, type MouseEvent, type SyntheticEvent } from "react";
import { Check, Copy, Lock } from "lucide-react";
import { Button } from "../components/Button";
import { Banner, Skeleton, TechnicalId, useDelayedFlag } from "../components/Feedback";
import { When } from "../components/RelativeTime";
import type { LocalDraft } from "../native-draft-storage";
import { explainCollabError, type CollabErrorInfo } from "./model";

/** Error that says what failed, what is kept and what to do; the code stays in details. */
export function CollabError({
  error,
  title,
  kept,
  onRetry,
}: {
  error: unknown;
  title?: string;
  kept?: string;
  onRetry?: () => void;
}) {
  const info: CollabErrorInfo = explainCollabError(error);
  return (
    <Banner
      tone={info.forbidden ? "warning" : "danger"}
      title={title ?? (info.forbidden ? "Accès refusé" : "L’opération n’a pas abouti")}
      actions={onRetry ? <Button size="sm" onClick={onRetry}>Réessayer</Button> : undefined}
    >
      <p>{info.message}</p>
      {kept && <p>{kept}</p>}
      {info.code && (
        <details className="collab-details">
          <summary>Détails techniques</summary>
          <TechnicalId value={info.code} label="Copier le code" />
        </details>
      )}
    </Banner>
  );
}

/** The button where the last press of each kind began, if any: of "touch", "pen" and "mouse", and of " ", the space bar. Two fingers at once make no click. */
const began = new Map<string, Element | null>();
/** The kind of the press that just ended, until its click. */
let ended: string | undefined;
/** The last click. */
let last = { timeStamp: -Infinity, clientX: 0, clientY: 0 };
/** Whether the click that is going on goes to no button. */
let stray = false;
const button = (target: EventTarget | null) => (target instanceof Element ? target.closest("button") : null);
window.addEventListener("pointerdown", ({ pointerType, target }) => began.set(pointerType, button(target)), true);
window.addEventListener("pointerup", (event) => event.button || (ended = event.pointerType), true); // Only the main button clicks.
window.addEventListener("keydown", ({ key, repeat, target }) => {
  if (repeat) return;
  ended = undefined; // Enter clicks at once. The space bar clicks when it is lifted, as a pointer does.
  if (key === " ") began.set(key, button(target));
}, true);
window.addEventListener("keyup", ({ key, target }) => key === " " && button(target) && (ended = key), true);
window.addEventListener("click", ({ detail, target, timeStamp, clientX, clientY }) => {
  const near = Math.hypot(clientX - last.clientX, clientY - last.clientY) < 48 && timeStamp - last.timeStamp < 500;
  // Safari takes each tap of a finger, or of a pen, for the first one. A reading aid clicks without a press.
  stray = detail > 1 || (!!ended && ((near && ["touch", "pen"].includes(ended)) || began.get(ended) !== button(target)));
  ended = undefined;
  last = { timeStamp, clientX, clientY };
}, true);
/**
 * For the root of a panel, where a button can take the place of another at any moment.
 * A press that began elsewhere, the second one of a double click or a double tap, and
 * Enter held down go to no button.
 */
export const firstPress = {
  onClickCapture: (event: MouseEvent) => stray && stop(event),
  onKeyDownCapture: (event: KeyboardEvent) => event.repeat && event.key === "Enter" && stop(event),
};
/** What the buttons of such a panel act on. Once it changed, what is still pressed goes to no button. */
export function useActsOn(...shown: unknown[]) {
  useLayoutEffect(() => began.clear(), [JSON.stringify(shown)]);
}
function stop(event: SyntheticEvent) {
  if (!button(event.target)) return;
  event.preventDefault();
  event.stopPropagation();
}

/** Drafts kept on this device for one form: several when two windows wrote at the same time. */
export function AvailableDrafts<Scope, Input>({
  drafts,
  title,
  text,
  disabled,
  onRestore,
  onDiscard,
}: {
  drafts: LocalDraft<Scope, Input>[];
  title: (draft: LocalDraft<Scope, Input>) => string;
  text: (input: Input) => string;
  disabled: boolean;
  onRestore: (draft: LocalDraft<Scope, Input>) => void;
  onDiscard: (draft: LocalDraft<Scope, Input>) => void;
}) {
  return drafts.map((draft) => (
    <Banner
      key={draft.id}
      tone="info"
      title={title(draft)}
      actions={
        <>
          <Button size="sm" disabled={disabled} onClick={() => onRestore(draft)}>
            Restaurer le brouillon
          </Button>
          <Button size="sm" variant="ghost" disabled={disabled} onClick={() => onDiscard(draft)}>
            Supprimer le brouillon
          </Button>
        </>
      }
    >
      Enregistré sur cet appareil <When value={new Date(draft.updatedAt).toISOString()} /> : « {text(draft.input).slice(0, 160)} »
    </Banner>
  ));
}

/** Skeleton rows shown only after a short delay, so fast answers never flash. */
export function DelayedRows({ active, rows = 4, label }: { active: boolean; rows?: number; label: string }) {
  const visible = useDelayedFlag(active);
  if (!active) return null;
  return (
    <div className="collab-skeleton" role="status" aria-live="polite">
      <span className="layrs-visually-hidden">{label}</span>
      {visible &&
        Array.from({ length: rows }, (_, index) => (
          <div key={index} className="collab-skeleton__row">
            <Skeleton width={28} height={28} />
            <div className="collab-skeleton__text">
              <Skeleton width={`${70 - index * 8}%`} />
              <Skeleton width={`${40 - index * 4}%`} height={10} />
            </div>
          </div>
        ))}
    </div>
  );
}

export function CopyButton({ value, label, done = "Copié" }: { value: string; label: string; done?: string }) {
  const [state, setState] = useState<"idle" | "done" | "failed">("idle");
  useEffect(() => {
    if (state === "idle") return;
    const timer = window.setTimeout(() => setState("idle"), 2000);
    return () => window.clearTimeout(timer);
  }, [state]);
  return (
    <Button
      size="sm"
      icon={state === "done" ? <Check aria-hidden size={14} /> : <Copy aria-hidden size={14} />}
      onClick={() =>
        navigator.clipboard?.writeText(value).then(
          () => setState("done"),
          () => setState("failed"),
        ) ?? setState("failed")
      }
    >
      <span aria-live="polite">{state === "done" ? done : state === "failed" ? "Copie impossible : sélectionnez le texte" : label}</span>
    </Button>
  );
}

export function LockedContent() {
  return (
    <span className="collab-locked">
      <Lock aria-hidden size={14} />
      Contenu non accessible
    </span>
  );
}

/** Collapsible technical references, never the primary information. */
export function TechnicalDetails({ items, summary = "Détails techniques" }: { items: { label: string; value: string | null | undefined; copy?: string }[]; summary?: string }) {
  const shown = items.filter((item): item is { label: string; value: string; copy?: string } => Boolean(item.value));
  if (!shown.length) return null;
  return (
    <details className="collab-details">
      <summary>{summary}</summary>
      <dl className="collab-facts">
        {shown.map((item) => (
          <div key={item.label}>
            <dt>{item.label}</dt>
            <dd>
              <TechnicalId value={item.value} label={item.copy ?? "Copier"} />
            </dd>
          </div>
        ))}
      </dl>
    </details>
  );
}
