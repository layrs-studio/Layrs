import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { explainError, type ErrorContext } from "./errors";
import { readActivity, saveActivity, type ActivityEntry, type ActivityKind, type ActivityOutcome } from "./serverMemory";

export type Transfer = {
  entryId: string;
  transferId: string | null;
  kind: ActivityKind;
  label: string;
  startedAt: string;
  steps: string[];
  cancelling: boolean;
};

export type Notice = { tone: "success" | "info" | "warning" | "danger"; title: string; body?: string; detail?: string };

/** What the answer to a server operation says about its effect. */
export type OperationReply = {
  receipt?: { status: string };
  received?: { divergent: boolean };
  conflicted?: boolean;
  state?: { worktree: { checkoutRoot: string } };
};

type Start = { kind: ActivityKind; label: string; origin: string; transferId?: string | null };

const isPublication = (kind: ActivityKind) => kind === "publish" || kind === "publishIntegrate" || kind === "candidates";
const now = () => new Date().toISOString();

/** The transfers in progress, by folder: they go on when the page of their folder is left. */
const running = new Map<string, Transfer>();
const listeners = new Set<() => void>();

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => void listeners.delete(listener);
}

function show(root: string, next: Transfer | null) {
  if (next) running.set(root, next);
  else running.delete(root);
  for (const listener of listeners) listener();
}

/** The transfer in progress for a folder, and the log of its operations. */
export function useTransfers(root: string) {
  // A form can name another folder while the transfer it started goes on.
  const followed = useRef(root);
  if (!running.has(followed.current)) followed.current = root;
  const transfer = useSyncExternalStore(subscribe, () => running.get(followed.current) ?? null);
  const [activity, setActivity] = useState<ActivityEntry[]>(() => readActivity(root));

  useEffect(() => {
    // Marked running, but not in progress here: Layrs stopped during that transfer.
    for (const entry of readActivity(root).filter((item) => item.outcome === "running" && item.id !== running.get(root)?.entryId)) {
      saveActivity(root, {
        ...entry,
        outcome: "interrupted",
        endedAt: entry.endedAt ?? now(),
        message: isPublication(entry.kind)
          ? "Layrs s’est arrêté pendant cette publication. Relancez Publier : la même publication est rejouée pour connaître son résultat, sans doublon. Vos captures locales sont conservées."
          : "Layrs s’est arrêté pendant ce transfert. Les fichiers locaux n’ont été remplacés qu’après vérification ; relancez l’opération si besoin.",
      });
    }
    const read = () => setActivity(readActivity(root));
    read();
    return subscribe(read);
  }, [root]);

  /** Shows and records an operation that starts. The returned function ends it. */
  const begin = useCallback(
    ({ kind, label, origin, transferId = null }: Start) => {
      const entry: ActivityEntry = {
        id: crypto.randomUUID(),
        kind,
        label,
        origin,
        startedAt: now(),
        outcome: "running",
        steps: [transferId ? "Transfert démarré, annulable" : "Démarré"],
      };
      saveActivity(root, entry);
      show(root, { entryId: entry.id, transferId, kind, label, startedAt: entry.startedAt, steps: entry.steps, cancelling: false });
      return (outcome: ActivityOutcome, message: string, lastStep: string) => {
        saveActivity(root, { ...entry, endedAt: now(), outcome, message, steps: [...(running.get(root)?.steps ?? entry.steps), lastStep] });
        show(root, null);
      };
    },
    [root],
  );

  /** Asks to stop the transfer in progress; its own answer says what became of it. */
  const cancel = useCallback(
    async (send: (transferId: string) => Promise<{ status: string }>) => {
      const folder = followed.current;
      const active = running.get(folder);
      if (!active?.transferId || active.cancelling) return;
      const update = (step: string, cancelling: boolean) => {
        const current = running.get(folder);
        if (current?.entryId === active.entryId) show(folder, { ...current, cancelling, steps: [...current.steps, step] });
      };
      update("Arrêt demandé", true);
      try {
        const { status } = await send(active.transferId);
        update(describeCancellation(status, active.kind), status !== "notFound");
      } catch (cause) {
        update(`Demande d’arrêt non transmise : ${explainError(cause, "remote").title}`, false);
      }
    },
    [],
  );

  return { transfer, activity, begin, cancel };
}

function describeCancellation(status: string, kind: ActivityKind) {
  if (status === "notFound") return "Annulation indisponible pour le moment. Réessayez si le transfert reste actif.";
  if (status !== "tooLate") return "Arrêt demandé. Le résultat du transfert précisera si l’annulation a pu être effectuée.";
  return isPublication(kind)
    ? "La publication a déjà été engagée ; attendez son reçu."
    : "L’application locale a déjà commencé ; attendez son résultat.";
}

const successTitles: Record<string, string> = {
  publishCandidates: "Captures candidates admises. Les têtes distantes restent inchangées ; prévisualisez maintenant votre choix.",
  publish: "Publication confirmée par le serveur.",
  receive: "Réception terminée et vérifiée.",
  clone: "Projet récupéré et vérifié.",
  cloneProjection: "Projet récupéré et vérifié.",
  cloneProjectionSelected: "Projet récupéré et vérifié.",
  provision: "Projet créé sur le serveur.",
  migrateProjection: "Accès limité créé. Ce dossier et son historique sont conservés.",
};

export function describeSuccess(action: string, reply: OperationReply): Notice {
  if (reply.received?.divergent)
    return {
      tone: "warning",
      title: "Réception terminée. Plusieurs têtes sont conservées ; une intégration reste nécessaire.",
      body: "Préparez une fusion pour réunir les têtes.",
    };
  if (reply.conflicted)
    return {
      tone: "warning",
      title: reply.received ? "Réception terminée. Des conflits restent à résoudre." : "Projet récupéré. Ses conflits ne sont pas résolus.",
      body: reply.received ? "Le dossier garde ses fichiers jusqu’à leur résolution." : "Le dossier reste vide jusqu’à leur résolution.",
    };
  return {
    tone: "success",
    title: successTitles[action] ?? "Opération terminée.",
    body: action === "publish" ? "Le reçu du serveur est appliqué sur cet ordinateur." : undefined,
  };
}

export function describeFailure(cause: unknown, context: ErrorContext) {
  const { title, body, detail, signedOut, cancelled, unconfirmed } = explainError(cause, context);
  const outcome: ActivityOutcome = cancelled ? "cancelled" : unconfirmed ? "unconfirmed" : "failed";
  const tone: Notice["tone"] = cancelled ? "info" : unconfirmed ? "warning" : "danger";
  const notice: Notice = { tone, title, body, detail: cancelled ? undefined : detail };
  return { signedOut, outcome, lastStep: cancelled ? "Annulé" : "Échec", notice };
}

/** The local folder an operation wrote to, if any. */
export function changedFolder(action: { action: string; destination?: unknown }, reply: OperationReply, root: string) {
  if (action.action === "migrateProjection") return String(action.destination);
  if (["clone", "cloneProjection", "cloneProjectionSelected", "receive", "publish", "provision"].includes(action.action))
    return reply.state?.worktree.checkoutRoot || root;
}
