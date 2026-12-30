import { useEffect, useMemo, useState } from "react";
import { FileLock } from "lucide-react";
import { Button } from "../components/Button";
import { Avatar, Banner, Card, EmptyState, Loading } from "../components/Feedback";
import { SelectField } from "../components/Field";
import {
  validateNativeProjectionContext,
  validateNativeProjectionPage,
  type NativeProjectionContext,
  type NativeProjectionPage,
  type NativeProjectionPageEntry,
  type NativeProjectionPageRequest,
} from "../native-remote-project-files-model";
import { accessLevel, editablePathPolicy, pathAccess } from "./access-model";
import { describeAccessChange, planAccessChange } from "./accessChange";
import { AccessDetail, type AccessChoice } from "./AccessDetail";
import { AccessTree, levelIcons, type EntryAccess, type TreeEntry } from "./AccessTree";
import { PanelError } from "./PanelError";
import { PolicyChangeDialog, alreadySent, policyWasUncertain, type PreparedPolicyChange } from "./PolicyChangeDialog";
import { personName, type Person, type PolicyPreview, type PolicyTransport } from "./types";
import type { Directory } from "./useDirectory";
import { usePendingPolicy } from "./usePendingPolicy";
import { useTask } from "./useTask";

const PAGE = 200;

/**
 * Accès aux fichiers: one person, the project's paths and their
 * effective rights. Your own rights come from the server's projection; other
 * people's are explained from the rules the server returned. Changes go
 * through a server-bound preview, then an explicit confirmation.
 */
export function AccessPanel({
  scope,
  directory,
  policy,
  loadContext,
  loadPage,
  self,
  projectName,
  canChange,
  onChanged,
  recoverPendingPolicy,
}: {
  scope: string;
  directory: Directory;
  policy?: PolicyTransport;
  loadContext: () => Promise<unknown>;
  loadPage: (request: NativeProjectionPageRequest) => Promise<unknown>;
  self: Person | null;
  projectName: string;
  /** Capability hint `managePolicy`; null when unknown. */
  canChange: boolean | null;
  onChanged?: () => void;
  /** Desktop may recover a durable native policy intent before any new preview. */
  recoverPendingPolicy?: () => Promise<PolicyPreview | null>;
}) {
  const task = useTask(scope);
  const [context, setContext] = useState<NativeProjectionContext | null>(null);
  const [layerId, setLayerId] = useState("");
  const [stepId, setStepId] = useState("");
  const [page, setPage] = useState<NativeProjectionPage | null>(null);
  const [entries, setEntries] = useState<NativeProjectionPageEntry[]>([]);
  const [subject, setSubject] = useState(self?.principalId ?? "");
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [selected, setSelected] = useState("");
  const [change, setChange] = useState<AccessChoice>({ kind: "exact", access: "read", others: "allow" });
  const [prepared, setPrepared] = useState<PreparedPolicyChange | null>(null);
  const pendingPolicy = usePendingPolicy(scope, recoverPendingPolicy);
  const selfId = self?.principalId ?? "";
  const { policies, canAdminister, management } = directory;

  async function readPaths(live: () => boolean, current: NativeProjectionContext, step: string, previous: NativeProjectionPage | null) {
    const request: NativeProjectionPageRequest = {
      stepId: step,
      expectedPolicySetId: current.currentPolicySetId,
      expectedAuthorizationEpoch: current.authorizationEpoch,
      cursor: previous?.nextCursor ?? null,
      limit: PAGE,
    };
    const next = validateNativeProjectionPage(await loadPage(request), current, request, previous);
    if (!live()) return;
    setPage(next);
    setEntries((known) => (previous ? [...known, ...next.entries] : next.entries));
  }

  const open = (keepSelection = false) =>
    task.run("context", async (live) => {
      const current = validateNativeProjectionContext(await loadContext());
      if (!live()) return;
      setContext(current);
      const layer = current.layers.find((item) => item.record.layerId === layerId) ?? current.layers.find((item) => item.headStepIds.length) ?? null;
      const step = layer && (layer.headStepIds.includes(stepId) ? stepId : layer.headStepIds[0]);
      setLayerId(layer?.record.layerId ?? "");
      setStepId(step ?? "");
      setPage(null);
      setEntries([]);
      if (!keepSelection) setSelected("");
      if (step) await readPaths(live, current, step, null);
    }, "Les chemins du projet n’ont pas pu être lus.");

  function showStep(step: string) {
    // Another version may still be read: its paths are no longer wanted.
    task.invalidate();
    setStepId(step);
    setPage(null);
    setEntries([]);
    if (context && step) void task.run("paths", (live) => readPaths(live, context, step, null));
  }

  useEffect(() => {
    setSubject(selfId);
    void open();
  }, [scope, selfId]);

  const byPath = useMemo(() => new Map(entries.map((entry) => [entry.path, entry])), [entries]);
  const tree: TreeEntry[] = useMemo(
    () => entries.filter((entry) => entry.target.kind !== "tombstone").map((entry) => ({ path: entry.path, directory: entry.target.kind === "tree" })),
    [entries],
  );
  const subjects: Person[] = useMemo(() => {
    const list = canAdminister ? [...directory.members] : [];
    if (self && !list.some((person) => person.principalId === self.principalId)) list.push(self);
    return list.sort((a, b) => (a.principalId === selfId ? -1 : b.principalId === selfId ? 1 : a.displayName.localeCompare(b.displayName, "fr")));
  }, [canAdminister, directory.members, self, selfId]);
  const own = subject === selfId;
  const subjectName = own ? "vous" : personName(directory.people, subject);
  const noPathRules = policies !== null && !policies.some((item) => item.parsed && item.parsed.version !== 1);

  const evaluate = (path: string) => (policies ? pathAccess(policies, subject, path) : null);
  const access = (path: string): EntryAccess => {
    const explained = evaluate(path);
    const entry = byPath.get(path);
    if (own && entry)
      return { level: entry.writable ? "write" : entry.contentReadable ? "read" : "none", reason: explained?.readReason ?? null, source: "server" };
    if (!explained) return null;
    return { level: accessLevel(explained), reason: explained.read ? explained.writeReason : explained.readReason, source: "rules" };
  };

  const selectedEntry = byPath.get(selected);
  const selectedIsDirectory = selectedEntry ? selectedEntry.target.kind === "tree" : tree.some((item) => item.path.startsWith(`${selected}/`));
  const explained = selected ? evaluate(selected) : null;
  const changeBlocked = !policy
    ? "Modification des règles indisponible dans cette application."
    : !canAdminister || canChange === false
      ? "Demandez à un administrateur du projet de modifier cet accès."
      : !policies
        ? directory.loading
          ? "Lecture des règles d’accès…"
          : "Les règles actuelles n’ont pas pu être lues."
        : undefined;

  useEffect(() => {
    if (!selected) return;
    setChange((value) => ({ ...value, kind: selectedIsDirectory ? "subtree" : "exact", access: explained ? accessLevel(explained) : value.access }));
    // Only when the selection or the person changes.
  }, [selected, subject]);

  async function prepare() {
    if (pendingPolicy.preview) return resumePending(pendingPolicy.preview);
    const { rules: read } = directory;
    if (!policy || !policies || !read || !selected) return;
    await task.run("prepare", async (live) => {
      const plan = planAccessChange(policies, read.policies, { principalId: subject, path: selected, ...change }, tree.map((item) => item.path));
      const { replaced, rules } = plan;
      const { preview } = await policy<{ preview: PolicyPreview }>(
        replaced ? { action: "previewReplacePolicyRules", policyId: replaced.policyId, rules } : { action: "previewPolicyRules", rules },
      );
      if (!live()) return;
      const resuming = policyWasUncertain(preview);
      if (!resuming && (preview.expectedPolicySetId !== read.policySetId || preview.expectedAuthorizationEpoch !== read.authorizationEpoch))
        throw new Error("Les règles ont changé depuis leur lecture. Rechargez la page avant de préparer ce changement.");
      const name = own ? "Vous" : subjectName;
      const where = change.kind === "subtree" ? `dossier « ${selected} » et son contenu` : `« ${selected} »`;
      setPrepared({
        title: "Confirmer le changement d’accès",
        subject: resuming ? `Projet ${projectName} · demande de politique déjà envoyée` : `${name} · ${where} · projet ${projectName}`,
        effects: resuming ? [alreadySent] : describeAccessChange(plan, { others: change.others, managed: management?.mode === "managed", own }),
        preview,
        confirmLabel: "Appliquer ce changement",
        successTitle: "Accès appliqué",
        danger: resuming || plan.reducing,
      });
    }, "L’aperçu n’a pas pu être préparé.");
  }

  function resumePending(preview: PolicyPreview) {
    setPrepared({
      title: "Reprendre la modification en attente",
      subject: `Projet ${projectName} · demande de politique déjà envoyée`,
      effects: ["Le résultat de cette demande exacte reste inconnu. Rejouez l’aperçu conservé par Desktop pour obtenir son reçu ; aucune nouvelle règle n’est préparée à partir de la politique actuelle."],
      preview,
      confirmLabel: "Réessayer ce même aperçu",
      successTitle: "Politique appliquée",
      danger: true,
    });
  }

  const layer = context?.layers.find((item) => item.record.layerId === layerId);
  const unread = !context || (stepId !== "" && !page);
  return (
    <div className="access-layout">
      <Subjects people={subjects} selfId={selfId} shown={subject} onShow={setSubject} everyone={canAdminister} />

      <div className="access-main">
        {pendingPolicy.error && <Banner tone="warning">{pendingPolicy.error}</Banner>}
        {pendingPolicy.preview && (
          <Banner tone="warning" title="Modification de politique en attente">
            Le résultat de cette demande reste à confirmer. <Button onClick={() => pendingPolicy.preview && resumePending(pendingPolicy.preview)}>Reprendre la modification en attente</Button>
          </Banner>
        )}
        <PanelError error={task.error} onRetry={unread && open} />
        {directory.rulesError && <Banner tone="warning">{directory.rulesError}</Banner>}
        {noPathRules && (
          <Banner tone="info" title="Aucune règle de fichier">
            Chaque personne accède aux fichiers selon son rôle dans le projet.
          </Banner>
        )}
        {context && context.layers.length > 0 && (
          <div className="team-grid-2">
            <SelectField
              label="Layer"
              value={layerId}
              onChange={(event) => {
                const next = context.layers.find((item) => item.record.layerId === event.target.value);
                setLayerId(event.target.value);
                showStep(next?.headStepIds[0] ?? "");
              }}
            >
              {context.layers.map((item) => (
                <option key={item.record.layerId} value={item.record.layerId} disabled={!item.headStepIds.length}>
                  {item.record.name}
                </option>
              ))}
            </SelectField>
            {layer && layer.headStepIds.length > 1 && (
              <SelectField
                label="Version publiée"
                hint="Ce Layer a plusieurs têtes : une intégration est nécessaire."
                value={stepId}
                onChange={(event) => showStep(event.target.value)}
              >
                {layer.headStepIds.map((id, index) => (
                  <option key={id} value={id}>
                    Tête {index + 1} · {id.slice(7, 15)}
                  </option>
                ))}
              </SelectField>
            )}
          </div>
        )}
        <Card className="access-tree-card">
          <div className="access-tree__head">
            <h2 className="team-section-title">Chemins et droits {own ? "(vous)" : `de ${subjectName}`}</h2>
            <span className="team-legend">
              <span className="access-level access-level--write">{levelIcons.write} Écriture</span>
              <span className="access-level access-level--read">{levelIcons.read} Lecture</span>
              <span className="access-level access-level--none">{levelIcons.none} Interdit</span>
            </span>
          </div>
          {unread ? (
            !task.error && <Loading label="Lecture des chemins…" />
          ) : !tree.length ? (
            <EmptyState compact icon={<FileLock size={22} />} title="Aucun chemin publié à afficher">
              Publiez une première capture sur ce Layer pour régler les accès fichier par fichier.
            </EmptyState>
          ) : (
            <AccessTree
              entries={tree}
              access={access}
              expanded={expanded}
              onToggle={(path) =>
                setExpanded((value) => {
                  const next = new Set(value);
                  if (next.has(path)) next.delete(path);
                  else next.add(path);
                  return next;
                })
              }
              selected={selected}
              onSelect={setSelected}
              label={`Chemins du projet et droits ${own ? "de votre compte" : `de ${subjectName}`}`}
            />
          )}
          {page?.nextCursor && (
            <Button busy={task.pending === "paths"} busyLabel="Lecture…" onClick={() => context && void task.run("paths", (live) => readPaths(live, context, stepId, page))}>
              Charger plus de chemins
            </Button>
          )}
          <p className="team-muted team-small">
            {own
              ? "Vos droits sont ceux confirmés par le serveur pour cette version. Les chemins interdits gardent leur nom visible ; leur contenu reste protégé."
              : "Droits calculés à partir des règles lues sur le serveur ; le serveur reste seul juge à chaque action."}
          </p>
        </Card>
      </div>

      <AccessDetail
        path={selected}
        owner={own ? "Vos droits" : `Droits de ${subjectName}`}
        access={access(selected)}
        explained={explained}
        loading={directory.loading}
        blocked={changeBlocked}
        custom={management?.mode === "custom"}
        newRule={!policies || !editablePathPolicy(policies, subject)}
        choice={change}
        onChoose={setChange}
        preparing={task.pending === "prepare"}
        onPrepare={() => void prepare()}
      />

      {policy && (
        <PolicyChangeDialog
          value={prepared}
          policy={policy}
          onClose={() => setPrepared(null)}
          onReceipt={pendingPolicy.clear}
          onApplied={async () => {
            await directory.reload();
            onChanged?.();
            await open(true);
          }}
        />
      )}
    </div>
  );
}

function Subjects({ people, selfId, shown, onShow, everyone }: { people: Person[]; selfId: string; shown: string; onShow: (principalId: string) => void; everyone: boolean }) {
  return (
    <Card className="access-subjects">
      <h2 className="team-section-title">Personne</h2>
      {!everyone && <p className="team-muted">Vous voyez vos propres accès. Les administrateurs du projet voient ceux de chaque membre.</p>}
      <ul className="team-picker__list" aria-label="Personne dont afficher les accès">
        {people.map((person) => (
          <li key={person.principalId}>
            <button type="button" className="team-picker__option" aria-pressed={shown === person.principalId} onClick={() => onShow(person.principalId)}>
              <Avatar name={person.displayName} size={28} />
              <span className="team-picker__name">
                {person.displayName}
                {person.principalId === selfId && <small> · vous</small>}
              </span>
            </button>
          </li>
        ))}
      </ul>
      <p className="team-muted team-small">Les règles de fichiers s’appliquent aux personnes. Une équipe donne un rôle sur tout le projet (onglet Équipes).</p>
    </Card>
  );
}
