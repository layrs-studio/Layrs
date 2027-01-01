import { useEffect, useRef, useState } from "react";
import { Bookmark, GitBranch, RefreshCw, Send, ShieldOff, Tag } from "lucide-react";
import { Button } from "../components/Button";
import { Dialog } from "../components/Dialog";
import { Badge, Banner, Card, EmptyState } from "../components/Feedback";
import { TextAreaField } from "../components/Field";
import { When } from "../components/RelativeTime";
import { Tabs } from "../components/Tabs";
import { useToast } from "../components/Toast";
import { formatDateTime } from "../foundation/format";
import { captureTitle, denied, personInSentence } from "./model";
import { CollabError, DelayedRows, firstPress, TechnicalDetails, useActsOn } from "./parts";
import type { CollabCapabilities, CollabTransport, PeopleDirectory, ProjectReferences, PublicationHistory, ReleaseEntry } from "./types";
import { useScopedTasks } from "./useScopedTasks";

export type ReleasesTab = "releases" | "markers";

function publicationState(history: PublicationHistory | null) {
  if (!history) return null;
  if (history.activePublicationId) return { label: "Publication active", tone: "success" as const };
  if (history.events.at(-1)?.event.kind === "revoked") return { label: "Publication révoquée", tone: "warning" as const };
  return { label: "Non publiée", tone: "info" as const };
}

/**
 * Named states of the project. A marker names a capture; a release can
 * be published to the team, and a publication can be revoked. Publication
 * designates one exact version; revocation keeps its manifest and history.
 */
export function Releases({
  scope,
  transport,
  references,
  people,
  tab,
  onTabChange,
  capabilities,
}: {
  scope: string;
  transport: CollabTransport;
  capabilities?: CollabCapabilities;
  references: ProjectReferences;
  people?: PeopleDirectory;
  tab: ReleasesTab;
  onTabChange: (tab: ReleasesTab) => void;
}) {
  return (
    <section className="collab-releases" aria-label="Versions et repères" {...firstPress}>
      <Tabs
        label="Versions et repères"
        value={tab}
        onChange={onTabChange}
        items={[
          { id: "releases", label: "Versions publiables" },
          { id: "markers", label: "Repères", count: references.markers.length },
        ]}
      >
        {tab === "releases" ? (
          denied(capabilities, "readReleases") ? (
            <Banner tone="warning" title="Versions non accessibles">
              Votre compte ne peut pas consulter les publications de versions de ce projet.
            </Banner>
          ) : (
            <ReleaseList scope={scope} transport={transport} references={references} people={people} capabilities={capabilities} />
          )
        ) : (
          <MarkerList references={references} />
        )}
      </Tabs>
      <LayerHeads references={references} />
    </section>
  );
}

/** A publication of a version, or the revocation of the one that is `revoked`, that was not confirmed. */
type Failure = { revoked?: string | null; cause: unknown };

/** Mounted per scope, as the whole page is. */
function ReleaseList({
  scope,
  transport,
  references,
  people,
  capabilities,
}: {
  scope: string;
  transport: CollabTransport;
  references: ProjectReferences;
  people?: PeopleDirectory;
  capabilities?: CollabCapabilities;
}) {
  const tasks = useScopedTasks(scope);
  const [releases, setReleases] = useState<ReleaseEntry[] | null>(null);
  const [selected, setSelected] = useState("");
  const [error, setError] = useState<unknown>(null);
  const [failures, setFailures] = useState<Record<string, Failure | null>>({});
  const [refreshes, setRefreshes] = useState(0);
  const toast = useToast();
  const pending = useRef(new Map<string, string>());
  const release = releases?.find((item) => item.record.releaseId === selected);

  const setFailure = (releaseId: string, failure: Failure | null) => setFailures((known) => ({ ...known, [releaseId]: failure }));
  /** Reads the versions again, then the publications of the one shown. */
  const refresh = () => setRefreshes((count) => count + 1);

  /** Belongs to the list: a version left and shown again is still being published. Resolves to whether it was done. */
  function change(release: ReleaseEntry["record"], history: PublicationHistory, reason?: string) {
    const revoke = reason !== undefined;
    const command = { action: revoke ? "revokeRelease" : "publishRelease", release: release.releaseId, ...(revoke && { publication: history.activePublicationId }) };
    const body = { expectedLastEventId: history.lastEventObjectId, ...(revoke && { reason }) };
    // The same change sent again after a lost answer keeps its identifier.
    const signature = JSON.stringify({ command, body });
    const requestId = pending.current.get(signature) ?? crypto.randomUUID();
    pending.current.set(signature, requestId);
    return tasks.run(release.releaseId, async (alive) => {
      setFailure(release.releaseId, null);
      try {
        await transport({ ...command, request: { ...body, requestId } });
      } catch (cause) {
        if (alive()) toast.show({ tone: "danger", title: `${revoke ? "Révocation" : "Publication"} de ${release.version} non confirmée` });
        setFailure(release.releaseId, { revoked: revoke ? history.activePublicationId : undefined, cause });
        throw cause;
      }
      if (!alive()) return;
      toast.show({
        tone: "success",
        title: revoke ? `Publication de ${release.version} révoquée` : `Version ${release.version} publiée`,
        description: revoke ? "Le manifeste et l’historique restent conservés." : "Publication confirmée par le serveur.",
      });
      refresh();
    });
  }

  useEffect(() => {
    void tasks.read(
      "list",
      async (alive) => {
        setError(null);
        const response = await transport<{ releases: ReleaseEntry[] }>({ action: "listReleases" });
        if (!alive()) return;
        setReleases(response.releases);
        setSelected((current) => (response.releases.some((release) => release.record.releaseId === current) ? current : (response.releases[0]?.record.releaseId ?? "")));
      },
      setError,
    );
  }, [refreshes]);

  return (
    <div className="collab-split collab-split--releases">
      <div className="collab-split__list">
        <div className="collab-toolbar">
          <Button size="sm" icon={<RefreshCw aria-hidden size={14} />} busy={tasks.isBusy("list")} busyLabel="Actualisation…" onClick={refresh}>
            Actualiser
          </Button>
        </div>
        {error ? <CollabError error={error} title={releases ? "Versions non actualisées" : "Versions non chargées"} onRetry={refresh} /> : null}
        <DelayedRows active={tasks.isBusy("list") && !releases} label="Chargement des versions…" />
        {releases && !releases.length && (
          <EmptyState compact icon={<Tag size={20} />} title="Aucune version publiable">
            Les versions se créent depuis Desktop sur une capture, puis se publient ici pour l’équipe.
          </EmptyState>
        )}
        {releases && releases.length > 0 && (
          <ul className="collab-rows" aria-label="Versions du projet">
            {releases.map(({ record }) => (
              <li key={record.releaseId}>
                <button type="button" className="collab-row layrs-row-mark" aria-current={record.releaseId === selected ? "true" : undefined} onClick={() => setSelected(record.releaseId)}>
                  <span className="collab-row__icon" aria-hidden>
                    <Tag size={18} />
                  </span>
                  <span className="collab-row__text">
                    <span className="collab-row__title">{record.version}</span>
                    <span className="collab-row__meta">{record.title && record.title !== record.version ? record.title : captureTitle(record.targetStepId, references)}</span>
                  </span>
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>
      <div className="collab-split__detail" role="region" aria-label="Publication de la version">
        {release ? (
          <ReleaseDetail
            key={selected}
            transport={transport}
            release={release.record}
            refreshes={refreshes}
            busy={tasks.isBusy(selected)}
            failure={failures[selected] ?? null}
            onRead={() => setFailure(selected, null)}
            onChange={(history, reason) => change(release.record, history, reason)}
            references={references}
            people={people}
            capabilities={capabilities}
          />
        ) : (
          <EmptyState compact icon={<Tag size={20} />} title="Aucune version sélectionnée">
            Choisissez une version pour voir sa publication.
          </EmptyState>
        )}
      </div>
    </div>
  );
}

/** One version and its publications. Mounted per version, so nothing of one is shown or done under another. */
function ReleaseDetail({
  transport,
  release,
  refreshes,
  busy,
  failure,
  onRead,
  onChange,
  references,
  people,
  capabilities,
}: {
  transport: CollabTransport;
  release: ReleaseEntry["record"];
  /** Changes when the publications must be read again. */
  refreshes: number;
  /** A publication or a revocation of this version is in progress. */
  busy: boolean;
  failure: Failure | null;
  /** The publications were read since the failure: they tell the outcome. */
  onRead: () => void;
  /** Publishes this version, or revokes its publication for a reason. */
  onChange: (history: PublicationHistory, reason?: string) => Promise<boolean>;
  references: ProjectReferences;
  people?: PeopleDirectory;
  capabilities?: CollabCapabilities;
}) {
  const tasks = useScopedTasks(release.releaseId);
  const [history, setHistory] = useState<PublicationHistory | null>(null);
  const [error, setError] = useState<unknown>(null);
  /** The publications as they were when the confirmation was opened: another one is never revoked in their place. */
  const [revoking, setRevoking] = useState<PublicationHistory | null>(null);
  const [reason, setReason] = useState("");
  useActsOn(history?.lastEventObjectId);

  function load() {
    void tasks.read(
      "history",
      async (alive) => {
        setError(null);
        const value = await transport<PublicationHistory>({ action: "releasePublications", release: release.releaseId });
        if (!alive()) return;
        setHistory(value);
        if (failure) onRead();
      },
      (cause) => {
        setHistory(null);
        setError(cause);
      },
    );
  }

  useEffect(load, [refreshes]);

  async function revoke() {
    if (!revoking || !(await onChange(revoking, reason))) return;
    setRevoking(null);
    setReason("");
  }

  const reading = tasks.isBusy("history");
  const state = busy ? { label: "Opération en cours", tone: "info" as const } : reading ? null : publicationState(history);
  const waiting = reading ? "Lecture des publications…" : undefined;
  const unconfirmed = failure && (
    <CollabError
      error={failure.cause}
      title={failure.revoked ? "Révocation non confirmée" : "Publication non confirmée"}
      kept="Actualisez pour connaître l’état de cette version. Réessayer ne crée pas de doublon."
    />
  );

  /** The confirmation that is open is the one of the revocation that failed. */
  const again = revoking && failure?.revoked === revoking.activePublicationId;

  return (
    <div className="collab-release">
      <header className="collab-release__head">
        <h2>{release.version}</h2>
        {state && <Badge tone={state.tone}>{state.label}</Badge>}
      </header>
      {release.title && release.title !== release.version && <p>{release.title}</p>}
      {release.notes && <p className="collab-muted collab-thread__text">{release.notes}</p>}
      <dl className="collab-facts">
        <div>
          <dt>Cible</dt>
          <dd>{captureTitle(release.targetStepId, references)}</dd>
        </div>
        {release.createdAt && (
          <div>
            <dt>Créée</dt>
            <dd>{formatDateTime(release.createdAt)}</dd>
          </div>
        )}
      </dl>
      <TechnicalDetails items={[{ label: "Capture cible", value: release.targetStepId, copy: "Copier la capture" }, { label: "Version", value: release.releaseId }]} />
      {!again && unconfirmed}
      {error ? <CollabError error={error} title="Publications non chargées" onRetry={load} /> : null}
      <DelayedRows active={reading && !history} rows={2} label="Chargement des publications…" />
      {history && (
        <>
          <div className="collab-actions">
            {history.activePublicationId ? (
              <Button
                variant="danger"
                icon={<ShieldOff aria-hidden size={16} />}
                disabledReason={denied(capabilities, "revokeReleases") ? "Votre compte ne peut pas révoquer de publication dans ce projet." : busy ? "Opération en cours." : undefined}
                onClick={() => setRevoking(history)}
              >
                Révoquer la publication…
              </Button>
            ) : (
              <Button
                variant="primary"
                icon={<Send aria-hidden size={16} />}
                busy={busy}
                busyLabel="Publication…"
                disabledReason={denied(capabilities, "publishReleases") ? "Votre compte ne peut pas publier de version dans ce projet." : waiting}
                onClick={() => void onChange(history)}
              >
                Publier cette version
              </Button>
            )}
          </div>
          <p className="collab-muted">
            Publier rend cette version exacte disponible à l’équipe, sous réserve des protections du projet. Ce n’est pas une diffusion publique sur Internet.
          </p>
          <h3 className="collab-subtitle">Historique des publications</h3>
          {history.events.length ? (
            <ol className="collab-events" aria-label="Historique des publications">
              {history.events.map((entry) => (
                <li key={entry.eventObjectId}>
                  <strong>{entry.event.kind === "published" ? "Publiée" : "Révoquée"}</strong> <When value={entry.event.occurredAt} /> · par{" "}
                  {personInSentence(entry.event.actorId, people)}
                  {entry.event.reason && <p className="collab-thread__text">Motif : {entry.event.reason}</p>}
                </li>
              ))}
            </ol>
          ) : (
            <p className="collab-muted">Jamais publiée.</p>
          )}
        </>
      )}
      <Dialog
        open={Boolean(revoking)}
        onClose={() => setRevoking(null)}
        title={`Révoquer la publication de ${release.version}`}
        description={`L’équipe ne verra plus ${release.version} comme version publiée. Le manifeste, les fichiers et l’historique de la version sont conservés ; elle pourra être publiée de nouveau.`}
        footer={
          <>
            <Button onClick={() => setRevoking(null)}>Conserver la publication</Button>
            <Button variant="danger" busy={busy} busyLabel="Révocation…" disabledReason={!reason.trim() ? "Indiquez un motif." : waiting} onClick={() => void revoke()}>
              Révoquer {release.version}
            </Button>
          </>
        }
      >
        <TextAreaField label="Motif de révocation" value={reason} maxLength={4096} onChange={(event) => setReason(event.target.value)} />
        {again && unconfirmed}
      </Dialog>
    </div>
  );
}

function MarkerList({ references }: { references: ProjectReferences }) {
  if (!references.markers.length)
    return (
      <EmptyState compact icon={<Bookmark size={20} />} title="Aucun repère publié">
        Un repère nomme une capture importante. Il se crée depuis Desktop et n’est pas une version rendue disponible à l’équipe.
      </EmptyState>
    );
  return (
    <Card>
      <ul className="collab-points" aria-label="Repères publiés">
        {references.markers.map((marker) => (
          <li key={marker.markerId || `${marker.name}:${marker.targetStepId}`} className="collab-points__item">
            <Bookmark aria-hidden size={18} />
            <div className="collab-points__text">
              <h3>{marker.name}</h3>
              {marker.title && <p>{marker.title}</p>}
              {marker.notes && <p className="collab-muted collab-thread__text">{marker.notes}</p>}
              <p className="collab-muted">
                Cible : {captureTitle(marker.targetStepId, references)}
                {marker.createdAt ? (
                  <>
                    {" "}
                    · <When value={marker.createdAt} />
                  </>
                ) : null}
              </p>
              <TechnicalDetails items={[{ label: "Capture", value: marker.targetStepId, copy: "Copier la capture" }, { label: "Repère", value: marker.markerId }]} />
            </div>
            <Badge>Repère</Badge>
          </li>
        ))}
      </ul>
    </Card>
  );
}

function LayerHeads({ references }: { references: ProjectReferences }) {
  if (!references.layers.length) return null;
  return (
    <section aria-label="Layers publiés" className="collab-layers">
      <h2 className="collab-subtitle">Layers publiés</h2>
      <Card>
        <ul className="collab-points">
          {references.layers.map((layer) => (
            <li key={layer.layerId} className="collab-points__item">
              <GitBranch aria-hidden size={18} />
              <div className="collab-points__text">
                <h3>{layer.name}</h3>
                <p className="collab-muted">
                  {layer.heads.length === 0 ? "Aucune capture publiée" : layer.heads.length === 1 ? "Une dernière capture publiée" : `${layer.heads.length} têtes concurrentes`}
                </p>
                <TechnicalDetails items={layer.heads.map((head, index) => ({ label: layer.heads.length > 1 ? `Tête ${index + 1}` : "Dernière capture", value: head, copy: "Copier la capture" }))} />
              </div>
              {layer.heads.length > 1 && <Badge tone="warning">Plusieurs têtes : intégration nécessaire</Badge>}
            </li>
          ))}
        </ul>
      </Card>
      {references.restricted && <Banner tone="info">Accès limité : certains contenus de ce projet ne vous sont pas ouverts.</Banner>}
    </section>
  );
}
