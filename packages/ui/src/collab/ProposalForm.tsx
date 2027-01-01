import { useState, type FormEvent } from "react";
import { Button } from "../components/Button";
import { SelectField, TextField } from "../components/Field";
import { useLocalDraft } from "../native-draft-form";
import type { ReviewDraftIdentity } from "../native-review-drafts";
import { proposalDrafts, proposalRequest } from "../native-review-proposal-drafts";
import { namedCaptures } from "./model";
import { AvailableDrafts, CollabError, firstPress, useActsOn } from "./parts";
import type { CollabTransport, ProjectReferences, ReviewProposal } from "./types";
import { useScopedTasks } from "./useScopedTasks";

const OTHER = "__other";

/**
 * Create a review or propose a new version of an open one. The proposal is a
 * local draft (per server, account, project and review) until an
 * explicit send; a retry reuses the same key, so the server never duplicates it.
 */
export function ProposalForm({
  scope,
  transport,
  spaceId,
  references,
  draftIdentity,
  review,
  writable = true,
  unavailableReason,
  onDone,
  onCancel,
}: {
  scope: string;
  transport: CollabTransport;
  spaceId: string;
  references: ProjectReferences;
  draftIdentity: ReviewDraftIdentity;
  /** Latest version of the open review for a new version; absent for a new review. */
  review?: ReviewProposal;
  writable?: boolean;
  unavailableReason?: string;
  onDone: (proposal: ReviewProposal) => void;
  onCancel?: () => void;
}) {
  const tasks = useScopedTasks(`${scope}|proposal|${review?.reviewId ?? ""}`);
  const [customStep, setCustomStep] = useState(false);
  const latest = { ...draftIdentity, spaceId, reviewId: review?.reviewId ?? null, expectedVersion: review?.version ?? 0 };
  const draft = useLocalDraft(proposalDrafts, latest);
  const input = draft.input;
  /** Version this proposal follows: the last one when it was begun. */
  const { expectedVersion } = draft.scope;
  const late = expectedVersion < latest.expectedVersion;
  const blank = !Object.values(input).some(Boolean);
  const captures = namedCaptures(references);
  const knownStep = captures.some((option) => option.stepId === input.stepId);
  const knownLayer = references.layers.some((layer) => layer.layerId === input.layerId);
  const canWrite = !review || late || writable;
  const sending = tasks.isBusy("propose");
  useActsOn(latest, draft.scope, draft.key);

  let reason: string | undefined;
  if (!canWrite) reason = unavailableReason ?? "Cette revue n’accepte plus de nouvelle version.";
  else if (!input.title.trim()) reason = "Donnez un titre.";
  else if (!input.layerId) reason = "Choisissez le Layer cible.";
  else if (!input.stepId) reason = "Choisissez la capture proposée.";

  function submit(event: FormEvent) {
    event.preventDefault();
    if (reason) return;
    void tasks.run("propose", async (alive) => {
      const proposal = await draft.send(
        (input) => proposalRequest(draft.scope, input),
        (request) => transport<ReviewProposal>({ action: "propose", review: latest.reviewId, request }),
      );
      if (alive()) onDone(proposal);
    });
  }

  return (
    <form className="collab-form" {...firstPress} onSubmit={submit} aria-label={review ? "Nouvelle version de la proposition" : "Nouvelle revue"}>
      {late && (
        <div>
          <p className="collab-muted">
            Cette proposition suit la version {expectedVersion}, et la version {latest.expectedVersion} est arrivée depuis. Le serveur reconnaîtra un envoi
            déjà accepté, ou refusera une proposition devenue obsolète.
          </p>
          <Button size="sm" variant="ghost" disabled={sending} onClick={() => draft.change({}, latest)}>
            Proposer plutôt après la version {latest.expectedVersion}
          </Button>
        </div>
      )}
      <AvailableDrafts
        drafts={draft.others}
        disabled={sending}
        title={(item) => (item.scope.expectedVersion === latest.expectedVersion ? "Brouillon disponible" : `Brouillon qui suit la version ${item.scope.expectedVersion}`)}
        text={({ title }) => title || "Sans titre"}
        onRestore={draft.restore}
        onDiscard={draft.discard}
      />
      {review && blank && (
        <div>
          <Button size="sm" variant="ghost" onClick={() => draft.change({ title: review.title, layerId: review.layerId })}>
            Reprendre le titre et le Layer de la version {review.version}
          </Button>
        </div>
      )}
      <TextField label="Titre" value={input.title} maxLength={1024} disabled={sending} onChange={(event) => draft.change({ title: event.target.value })} />
      <SelectField label="Layer cible" value={knownLayer || !input.layerId ? input.layerId : OTHER} disabled={sending} onChange={(event) => draft.change({ layerId: event.target.value === OTHER ? input.layerId : event.target.value })}>
        <option value="">Choisir un Layer</option>
        {references.layers.map((layer) => (
          <option key={layer.layerId} value={layer.layerId}>
            {layer.name}
          </option>
        ))}
        {!knownLayer && input.layerId && <option value={OTHER}>Layer du brouillon (non listé)</option>}
      </SelectField>
      <SelectField
        label="Capture proposée"
        hint="Publiez d’abord depuis Desktop la capture à proposer ; seules les captures publiées sont listées."
        value={customStep || (!knownStep && input.stepId) ? OTHER : input.stepId}
        disabled={sending}
        onChange={(event) => {
          const value = event.target.value;
          setCustomStep(value === OTHER);
          if (value !== OTHER) draft.change({ stepId: value });
        }}
      >
        <option value="">Choisir une capture</option>
        {["Layers", "Versions", "Repères"].map((group) => {
          const items = captures.filter((option) => option.group === group);
          return items.length ? (
            <optgroup key={group} label={group}>
              {items.map((option) => (
                <option key={`${group}:${option.stepId}`} value={option.stepId}>
                  {option.label}
                </option>
              ))}
            </optgroup>
          ) : null;
        })}
        <option value={OTHER}>Autre capture publiée (référence technique)…</option>
      </SelectField>
      {(customStep || (!knownStep && input.stepId)) && (
        <TextField label="Référence de la capture proposée" value={input.stepId} maxLength={256} placeholder="blake3:…" disabled={sending} onChange={(event) => draft.change({ stepId: event.target.value.trim() })} />
      )}
      <details className="collab-details">
        <summary>Participants (facultatif)</summary>
        <TextField
          label="Références des comptes participants"
          value={input.participants}
          maxLength={32768}
          placeholder="principal:…, principal:…"
          hint="Séparées par des virgules. Le choix par nom arrivera avec l’annuaire des membres du projet."
          disabled={sending}
          onChange={(event) => draft.change({ participants: event.target.value })}
        />
      </details>
      {draft.notice && (
        <p className="collab-muted" role="status">
          {draft.notice}
        </p>
      )}
      <p className="collab-muted">
        Un brouillon enregistré reste sur cet appareil jusqu’à son envoi ou sa suppression ; l’envoi reste explicite.
      </p>
      {draft.failure ? <CollabError error={draft.failure.error} title="Proposition non envoyée" kept="Votre saisie est conservée ; un nouvel envoi ne crée pas de doublon." /> : null}
      <div className="collab-actions collab-actions--end">
        {draft.deletable && (
          <Button variant="ghost" onClick={draft.erase} disabled={sending}>
            Supprimer le brouillon local
          </Button>
        )}
        {onCancel && (
          <Button onClick={onCancel} disabled={sending}>
            Fermer
          </Button>
        )}
        <Button type="submit" variant="primary" busy={sending} busyLabel="Envoi…" disabledReason={reason}>
          {!review ? "Créer la revue" : late ? "Reprendre l’envoi de la proposition" : "Proposer cette nouvelle version"}
        </Button>
      </div>
    </form>
  );
}
