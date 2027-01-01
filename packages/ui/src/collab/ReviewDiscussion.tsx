import { memo, useCallback, useMemo, useRef, useState } from "react";
import { Check, CornerDownRight, FileCode2, MessageSquare, PencilLine, RotateCcw, X, XCircle } from "lucide-react";
import { Button } from "../components/Button";
import { Avatar, Badge, Banner, EmptyState } from "../components/Feedback";
import { TextAreaField, TextField } from "../components/Field";
import { When } from "../components/RelativeTime";
import { RowGroups } from "../components/RowGroups";
import { useToast } from "../components/Toast";
import { useStableCallback } from "../foundation/useStableCallback";
import { commentHistory, type CommentCorrection, type CommentCorrectionRequest, type ReviewCommentAction } from "../native-review-comment-history";
import { useLocalDraft } from "../native-draft-form";
import { reviewDrafts, type ReviewDraftIdentity, type ReviewDraftInput } from "../native-review-drafts";
import { actionVerb, decisionSuperseded, denied, personAvatarName, personInSentence, personLabel } from "./model";
import { AvailableDrafts, CollabError, firstPress, TechnicalDetails, useActsOn } from "./parts";
import type { CollabCapabilities, CollabTransport, PeopleDirectory, ReviewDetailData, ReviewProposal } from "./types";
import { useScopedTasks } from "./useScopedTasks";

const decisionToasts: Record<string, string> = {
  comment: "Commentaire publié",
  approve: "Approbation enregistrée",
  request_changes: "Demande de modifications enregistrée",
  close: "Revue fermée",
  reopen: "Revue rouverte",
};

/**
 * Discussion of one exact proposal version: thread, audited corrections and
 * the composer, which always writes on the current one. The comment stays in
 * its draft until the server confirms it; a retry reuses the same idempotency
 * key and never duplicates the comment.
 */
export function ReviewDiscussion({
  scope,
  transport,
  spaceId,
  detail,
  shown,
  current,
  people,
  draftIdentity,
  onChanged,
  capabilities,
}: {
  scope: string;
  capabilities?: CollabCapabilities;
  transport: CollabTransport;
  spaceId: string;
  detail: ReviewDetailData;
  shown: ReviewProposal;
  current: ReviewProposal;
  people?: PeopleDirectory;
  draftIdentity: ReviewDraftIdentity;
  onChanged: () => Promise<unknown>;
}) {
  const historical = shown.version !== current.version;
  const { reviewId, version } = current;
  const tasks = useScopedTasks(`${scope}|comment|${reviewId}`);
  const toast = useToast();
  const actions = useMemo(() => detail.actions.filter((action) => !historical || action.version === shown.version), [detail.actions, historical, shown.version]);
  const thread = useMemo(() => {
    const corrections = new Map<string, CommentCorrection[]>();
    for (const item of detail.commentCorrections ?? []) {
      const known = corrections.get(item.record.actionId);
      if (known) known.push(item);
      else corrections.set(item.record.actionId, [item]);
    }
    return new Map(detail.actions.map((action) => [action.actionId, threadEntry(reviewId, action, corrections.get(action.actionId) ?? [])]));
  }, [reviewId, detail.actions, detail.commentCorrections]);
  const target = { ...draftIdentity, spaceId, reviewId, version };
  const draft = useLocalDraft(reviewDrafts, target);
  const input = draft.input;
  /** The server refuses the answer to a comment of another version. */
  const replyTo = draft.scope.version === version ? input.replyTo : null;
  const answered = thread.get(replyTo ?? "");
  const change = (patch: Partial<ReviewDraftInput>) => draft.change({ replyTo, ...patch }, target);
  const sending = tasks.isBusy("mutation");
  const integrated = detail.lifecycle === "integrated";
  const closed = detail.lifecycle === "closed";
  useActsOn(version, detail.lifecycle, draft.key, replyTo);

  function decide(action: string) {
    void tasks.run("mutation", async (alive) => {
      await draft.send(
        // Only a comment answers another one.
        ({ body, path, line }) => ({ version, action, body, anchor: path ? { path, startLine: line, endLine: line } : null, replyTo: action === "comment" ? replyTo : null }),
        (request) => transport({ action: "decide", review: reviewId, request }),
      );
      if (!alive()) return;
      toast.show({ tone: "success", title: decisionToasts[action] ?? "Action enregistrée", description: `Version ${version}` });
      await onChanged();
    });
  }

  const correct = useStableCallback(async (comment: string, request: CommentCorrectionRequest) => {
    let failure: unknown = null;
    const ok = await tasks.run(
      "mutation",
      async (alive) => {
        await transport({ action: "correctComment", review: reviewId, comment, request });
        if (alive()) await onChanged();
      },
      (cause) => {
        failure = cause;
      },
    );
    if (!ok) throw failure ?? new Error("Une autre action est en cours.");
  });
  const reply = useStableCallback((replyTo: string) => change({ replyTo }));
  const row = useCallback(
    (action: ReviewCommentAction) => (
      <ThreadItem
        key={action.actionId}
        entry={thread.get(action.actionId)!}
        shownVersion={shown.version}
        currentVersion={version}
        historical={historical}
        repliedTo={thread.get(action.replyTo ?? "")}
        people={people}
        busy={sending}
        onReply={reply}
        onCorrect={correct}
      />
    ),
    [shown.version, version, historical, thread, people, sending, reply, correct],
  );

  let reason: string | undefined;
  if (historical) reason = "Version historique en lecture seule.";
  else if (denied(capabilities, "proposeReviews")) reason = "Votre compte ne peut pas écrire dans les revues de ce projet.";
  const decisionReason =
    reason ??
    (denied(capabilities, "decideReviews") ? "Votre compte ne peut pas approuver ni demander de modifications dans ce projet." : undefined) ??
    (integrated ? "La revue est déjà intégrée." : closed ? "Rouvrez la revue avant de décider." : undefined);

  return (
    <div className="collab-discussion" role="region" aria-label="Discussion" {...firstPress}>
      {actions.length ? (
        <ol className="collab-thread" aria-label="Fil de la revue">
          <RowGroups items={actions} size={20} row={row} />
        </ol>
      ) : (
        <EmptyState compact icon={<MessageSquare size={20} />} title="Aucun échange pour l’instant">
          Les commentaires et décisions de cette version apparaîtront ici.
        </EmptyState>
      )}

      {!historical && (
        <form
          className="collab-composer"
          aria-label="Répondre dans la revue"
          onSubmit={(event) => {
            event.preventDefault();
            if (!reason && input.body.trim()) decide("comment");
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter" && (event.ctrlKey || event.metaKey) && !reason && input.body.trim()) {
              event.preventDefault();
              decide("comment");
            }
          }}
        >
          <AvailableDrafts
            drafts={draft.others}
            disabled={sending}
            title={(item) => (item.scope.version === version ? "Brouillon disponible" : `Brouillon écrit pour la version ${item.scope.version}`)}
            text={({ body, path }) => body || path || "Sans texte"}
            onRestore={draft.restore}
            onDiscard={draft.discard}
          />
          {replyTo && (
            <p className="collab-reply">
              <CornerDownRight aria-hidden size={14} />
              {answered ? `Réponse à ${personInSentence(answered.action.actorPrincipalId, people)} : « ${answered.text.slice(0, 120)} »` : "Réponse à un commentaire pas encore affiché ici"}
              <Button size="sm" variant="ghost" icon={<X aria-hidden size={14} />} disabled={sending} onClick={() => change({ replyTo: null })}>
                Annuler la réponse
              </Button>
            </p>
          )}
          <TextAreaField
            label="Commentaire"
            value={input.body}
            maxLength={65536}
            rows={4}
            disabled={sending}
            hint="Ctrl+Entrée pour commenter. Le texte accompagne aussi une approbation ou une demande de modifications."
            onChange={(event) => change({ body: event.target.value })}
          />
          <details className="collab-details">
            <summary>Ancrer à un fichier (facultatif)</summary>
            <div className="collab-inline-fields">
              <TextField label="Chemin exact" value={input.path} maxLength={4096} disabled={sending} placeholder="docs/guide.md" onChange={(event) => change({ path: event.target.value })} />
              <TextField label="Ligne" type="number" min={1} max={2000000} value={input.line} disabled={sending} onChange={(event) => change({ line: Number(event.target.value) || 1 })} />
            </div>
          </details>
          {draft.failure ? (
            <CollabError
              error={draft.failure.error}
              title="Envoi non confirmé"
              kept={`Votre texte est conservé. ${draft.failure.latest.version === version ? "Réessayer ne crée pas de doublon." : `Il a pu être reçu pour la version ${draft.failure.latest.version} : relisez le fil avant de le renvoyer.`}`}
            />
          ) : null}
          {draft.notice && (
            <p className="collab-muted" role="status">
              {draft.notice}
            </p>
          )}
          <div className="collab-composer__actions">
            <div className="collab-actions">
              {closed ? (
                <Button variant="ghost" icon={<RotateCcw aria-hidden size={16} />} disabledReason={reason ?? (integrated ? "La revue est déjà intégrée." : undefined)} onClick={() => decide("reopen")}>
                  Rouvrir la revue
                </Button>
              ) : (
                <Button variant="ghost" icon={<XCircle aria-hidden size={16} />} disabledReason={reason ?? (integrated ? "La revue est déjà intégrée." : undefined)} onClick={() => decide("close")}>
                  Fermer la revue
                </Button>
              )}
              {draft.deletable && (
                <Button variant="ghost" disabled={sending} onClick={draft.erase}>
                  Supprimer le brouillon local
                </Button>
              )}
            </div>
            <div className="collab-actions">
              <Button disabledReason={decisionReason} icon={<X aria-hidden size={16} />} onClick={() => decide("request_changes")}>
                Demander des modifications
              </Button>
              <Button disabledReason={decisionReason} icon={<Check aria-hidden size={16} />} onClick={() => decide("approve")}>
                Approuver cette version
              </Button>
              <Button type="submit" variant="primary" busy={sending} busyLabel="Envoi…" disabledReason={reason ?? (!input.body.trim() ? "Écrivez un commentaire." : undefined)}>
                Commenter
              </Button>
            </div>
          </div>
          <p className="collab-muted">
            Un brouillon enregistré reste sur cet appareil jusqu’à son envoi ou sa suppression, et n’est jamais envoyé automatiquement. Approuver ne l’intègre pas : l’intégration est une étape distincte.
          </p>
        </form>
      )}
    </div>
  );
}

type ThreadEntry = { action: ReviewCommentAction; history: ReturnType<typeof commentHistory> | null; text: string };

/** The text an action has now: the original one, without history, when its corrections are not consistent. */
function threadEntry(reviewId: string, action: ReviewCommentAction, corrections: CommentCorrection[]): ThreadEntry {
  try {
    const history = commentHistory(reviewId, action, corrections);
    return { action, history, text: history.body };
  } catch {
    return { action, history: null, text: action.body };
  }
}

type Editor = { expectedRevision: number; body: string; reason: string };

const ThreadItem = memo(function ThreadItem({
  entry: { action, history, text },
  shownVersion,
  currentVersion,
  historical,
  repliedTo,
  people,
  busy,
  onReply,
  onCorrect,
}: {
  entry: ThreadEntry;
  shownVersion: number;
  currentVersion: number;
  historical: boolean;
  /** Comment this one answers. */
  repliedTo?: ThreadEntry;
  people?: PeopleDirectory;
  busy: boolean;
  onReply: (comment: string) => void;
  onCorrect: (comment: string, request: CommentCorrectionRequest) => Promise<void>;
}) {
  const [editor, setEditor] = useState<Editor | null>(null);
  const [error, setError] = useState(false);
  const pending = useRef({ signature: "", key: "" });
  const author = personLabel(action.actorPrincipalId, people);
  const superseded = decisionSuperseded(action, currentVersion);
  const own = Boolean(people?.currentPrincipalId) && people?.currentPrincipalId === action.actorPrincipalId;

  async function submit() {
    if (!editor) return;
    const request = { version: action.version, expectedRevision: editor.expectedRevision, body: editor.body, reason: editor.reason };
    const signature = JSON.stringify(request);
    if (pending.current.signature !== signature) pending.current = { signature, key: crypto.randomUUID() };
    setError(false);
    try {
      await onCorrect(action.actionId, { ...request, idempotencyKey: pending.current.key });
      pending.current = { signature: "", key: "" };
      setEditor(null);
    } catch {
      setError(true);
    }
  }

  return (
    <li className={["collab-thread__item", superseded && "collab-thread__item--superseded"].filter(Boolean).join(" ")}>
      <Avatar name={personAvatarName(action.actorPrincipalId, people)} size={32} />
      <article className="collab-thread__body" aria-label={`${author} ${actionVerb(action.action)}`}>
        <header className="collab-thread__head">
          <strong>{author}</strong>
          <span className="collab-muted">{actionVerb(action.action)}</span>
          {action.action === "approve" && !superseded && <Badge tone="success">Approbation</Badge>}
          {action.action === "request_changes" && !superseded && <Badge tone="danger">Modifications demandées</Badge>}
          {superseded && <Badge tone="warning">Décision sur la version {action.version} · ne compte plus</Badge>}
          {!superseded && action.version !== shownVersion && <Badge>Version {action.version}</Badge>}
          <span className="collab-muted">
            <When value={action.createdAt} />
          </span>
        </header>
        {action.anchor && (
          <p className="collab-anchor">
            <FileCode2 aria-hidden size={14} />
            {action.anchor.path} · ligne {action.anchor.startLine}
          </p>
        )}
        {repliedTo && (
          <p className="collab-quote">
            <CornerDownRight aria-hidden size={14} />
            En réponse à {personInSentence(repliedTo.action.actorPrincipalId, people)} : « {repliedTo.text.slice(0, 160)} »
          </p>
        )}
        {!history && <p role="alert">Historique de corrections indisponible : le texte affiché est l’original.</p>}
        {text && <p className="collab-thread__text">{text}</p>}
        {history && history.revision > 0 && (
          <details className="collab-details">
            <summary>Corrigé · historique des corrections ({history.revision})</summary>
            <ol className="collab-corrections">
              <li>
                <strong>Texte original</strong> · <When value={action.createdAt} />
                <p className="collab-thread__text">{action.body}</p>
              </li>
              {history.corrections.map((item) => (
                <li key={item.evidenceObjectId}>
                  <strong>Révision {item.record.revision}</strong> · <When value={item.record.correctedAt} />
                  <p className="collab-thread__text">{item.record.body}</p>
                  <p className="collab-muted">Motif : {item.record.reason}</p>
                </li>
              ))}
            </ol>
          </details>
        )}
        {!historical && action.action === "comment" && (
          <div className="collab-actions">
            {action.version === shownVersion && (
              <Button size="sm" variant="ghost" icon={<CornerDownRight aria-hidden size={14} />} disabledReason={busy ? "Une autre action est en cours." : undefined} onClick={() => onReply(action.actionId)}>
                Répondre
              </Button>
            )}
            {own && history && history.revision < 100 && !editor && (
              <Button
                size="sm"
                variant="ghost"
                icon={<PencilLine aria-hidden size={14} />}
                disabledReason={busy ? "Une autre action est en cours." : undefined}
                onClick={() => {
                  setEditor({ expectedRevision: history.revision, body: history.body, reason: "" });
                  setError(false);
                }}
              >
                Corriger mon commentaire
              </Button>
            )}
          </div>
        )}
        {editor && !historical && (
          <section className="collab-correction" aria-label="Correction auditée du commentaire">
            <p className="collab-muted">La correction conserve le texte original, son auteur et son ancrage. Elle ne modifie aucune décision.</p>
            <TextAreaField label="Commentaire corrigé" value={editor.body} maxLength={65536} disabled={busy} onChange={(event) => setEditor({ ...editor, body: event.target.value })} />
            <TextField label="Motif de correction" value={editor.reason} maxLength={4096} disabled={busy} onChange={(event) => setEditor({ ...editor, reason: event.target.value })} />
            {error && (
              <Banner tone="danger" title="Correction non confirmée">
                Vérifiez vos droits et la connexion ; si une autre révision a été publiée, rechargez la revue avant de reprendre. Votre texte reste ici.
              </Banner>
            )}
            <div className="collab-actions">
              <Button size="sm" disabled={busy} onClick={() => setEditor(null)}>
                Abandonner la correction
              </Button>
              <Button size="sm" variant="primary" busy={busy} busyLabel="Enregistrement…" disabledReason={!editor.body.trim() || !editor.reason.trim() ? "Indiquez le texte corrigé et un motif." : undefined} onClick={() => void submit()}>
                Enregistrer la correction
              </Button>
            </div>
          </section>
        )}
        <TechnicalDetails items={[{ label: "Auteur", value: action.actorPrincipalId, copy: "Copier" }, { label: "Action", value: action.actionId, copy: "Copier" }]} />
      </article>
    </li>
  );
});
