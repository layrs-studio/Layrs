import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Activity } from "lucide-react";
import {
  Banner,
  Button,
  EmptyState,
  InvitationInbox,
  Loading,
  PageHeader,
  ProjectActivity,
  SelectField,
  Tabs,
  navigate,
  segment,
  useLocation,
  type SpaceCatalogEntry,
  type SpaceCatalogPage,
} from "@layrs/ui";
import { administrationTransport } from "../app/transports";
import { useProjectContexts } from "../app/contexts";
import { rememberProject } from "../app/project";
import { describeError, useSession } from "../app/session";
import { openProject } from "./ProjectsPage";

type Tab = "invitations" | "activity";

/**
 * P18 · Boîte de réception: invitations received by this account, and the
 * activity of one selected project of the organisation selected in Studio.
 * No cross-project badge: an aggregate would need a dedicated server contract.
 */
export function InboxPage({ section }: { section?: string }) {
  const { api, principal } = useSession();
  const { query } = useLocation();
  const tab: Tab = section === "activity" ? "activity" : "invitations";
  const { selected: context } = useProjectContexts();
  const [projects, setProjects] = useState<SpaceCatalogEntry[]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [more, setMore] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const generation = useRef(0);
  const scope = `${location.origin}:${principal?.principalId ?? ""}`;
  const instance = useMemo(() => administrationTransport(api, ""), [api]);

  // The catalogue of the selected organisation, page by page: a page can be
  // empty and still have more. A failed read is an error, never "no project".
  const load = useCallback(
    async (from: string | null) => {
      if (!context) return;
      const request = generation.current;
      setLoading(true);
      setError("");
      try {
        const query = new URLSearchParams({ limit: "100", contextId: context.id });
        if (from) query.set("cursor", from);
        const page = await api<SpaceCatalogPage>(`/v3/spaces?${query}`);
        if (request !== generation.current) return;
        page.spaces.forEach((space) => rememberProject(space.spaceId, space.name, context.id));
        setProjects((current) => {
          const seen = new Set(current.map((project) => project.spaceId));
          return [...current, ...page.spaces.filter((space) => !seen.has(space.spaceId))];
        });
        setCursor(page.nextCursor);
        setMore(page.hasMore);
      } catch (cause) {
        if (request === generation.current) setError(describeError(cause));
      } finally {
        if (request === generation.current) setLoading(false);
      }
    },
    [api, context?.id],
  );

  useEffect(() => {
    generation.current++;
    setProjects([]);
    setCursor(null);
    setMore(false);
    setError("");
    if (context) void load(null);
    else setLoading(false);
  }, [load, context?.id, scope]);

  const names = useMemo(() => new Map(projects.map((project) => [project.spaceId, project.name])), [projects]);
  const projectName = useCallback((spaceId: string) => names.get(spaceId), [names]);
  const selected = query.get("project") ?? "";
  const chosen = projects.find((project) => project.spaceId === selected) ?? null;

  return (
    <div className="layrs-page">
      <PageHeader title="Boîte de réception" description="Ce qui attend votre réponse : invitations reçues et activité d’un projet." />
      <Tabs
        label="Boîte de réception"
        value={tab}
        onChange={(next) => navigate(next === "activity" ? "/inbox/activity" : "/inbox", { query: next === "activity" && selected ? { project: selected } : undefined })}
        items={[
          { id: "invitations", label: "Invitations" },
          { id: "activity", label: "Activité du projet" },
        ]}
      >
        {tab === "invitations" ? (
          <InvitationInbox
            scope={scope}
            administration={instance}
            projectName={projectName}
            onOpenProject={(spaceId) => openProject(spaceId)}
          />
        ) : error && !projects.length ? (
          <Banner
            tone="danger"
            title="La liste des projets n’a pas pu être chargée"
            actions={
              <Button size="sm" onClick={() => void load(cursor)}>
                Réessayer
              </Button>
            }
          >
            {error}
          </Banner>
        ) : loading && !projects.length ? (
          <Loading label="Lecture de vos projets…" />
        ) : !projects.length && !more ? (
          <EmptyState icon={<Activity size={22} />} title="Aucun projet accessible">
            Acceptez une invitation pour suivre l’activité d’un projet.
          </EmptyState>
        ) : (
          <div className="team-panel">
            <div className="team-panel--narrow">
              {error && <Banner tone="danger" title="La suite de la liste des projets n’a pas pu être chargée">{error}</Banner>}
              <SelectField
                label="Projet"
                value={selected}
                onChange={(event) => navigate("/inbox/activity", { query: { project: event.target.value || undefined } })}
              >
                <option value="">Choisir un projet…</option>
                {projects.map((project) => (
                  <option key={project.spaceId} value={project.spaceId}>
                    {project.name} · {project.workspace.name}
                  </option>
                ))}
              </SelectField>
              {more && (
                <div>
                  <Button size="sm" busy={loading} busyLabel="Chargement…" onClick={() => void load(cursor)}>
                    Afficher plus de projets
                  </Button>
                </div>
              )}
            </div>
            {chosen ? (
              <ActivityOf key={chosen.spaceId} project={chosen} scope={`${scope}:${chosen.spaceId}`} />
            ) : (
              <EmptyState compact icon={<Activity size={22} />} title="Choisissez un projet">
                L’activité est lue projet par projet ; rien n’est marqué comme lu sans votre action.
              </EmptyState>
            )}
          </div>
        )}
      </Tabs>
    </div>
  );
}

function ActivityOf({ project, scope }: { project: SpaceCatalogEntry; scope: string }) {
  const { api } = useSession();
  const transport = useMemo(() => administrationTransport(api, project.spaceId), [api, project.spaceId]);
  return (
    <ProjectActivity
      scope={scope}
      administration={transport}
      projectName={project.name}
      onOpenReview={(context) =>
        navigate(`/projects/${segment(project.spaceId)}/reviews/${segment(context.reviewId)}`, { query: { version: String(context.version) } })
      }
    />
  );
}
