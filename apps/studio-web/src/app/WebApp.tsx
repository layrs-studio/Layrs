import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { FileLock, FileText, FolderTree, History, Inbox, LogOut, MessageSquare, Palette, Settings, Settings2, Shield, Tag, User, Users } from "lucide-react";
import {
  AppShell,
  AllProjectsNav,
  AppearanceSettings,
  Avatar,
  Banner,
  Breadcrumbs,
  Button,
  CommandPalette,
  EmptyState,
  Loading,
  Menu,
  NavItem,
  NavSection,
  PersonalProjectsNav,
  PageHeader,
  SearchTrigger,
  StatusDot,
  ThemeSwitcher,
  ToastProvider,
  lazyPage,
  matchRoute,
  navigate,
  preloadPages,
  segment,
  setAppearance,
  useCommandPaletteShortcut,
  useLocation,
  type Command,
  type Crumb,
} from "@layrs/ui";
import { LoginPage } from "../pages/LoginPage";
import { ProjectsPage } from "../pages/ProjectsPage";
import { ProjectProvider, forgetKnownProjects, knownProjects, openProject, useProject } from "./project";
import { SessionProvider, useSession } from "./session";
import { ContextSelector, ProjectContextsProvider, useProjectContexts } from "./contexts";

// Loaded ahead of time in this order.
const FilesPage = lazyPage(() => import("../pages/FilesPage").then((module) => module.FilesPage));
const HistoryPage = lazyPage(() => import("../pages/HistoryPage").then((module) => module.HistoryPage));
const ReviewsPage = lazyPage(() => import("../pages/ReviewsPage").then((module) => module.ReviewsPage));
const ReviewDetailPage = lazyPage(() => import("../pages/ReviewDetailPage").then((module) => module.ReviewDetailPage));
const VersionsPage = lazyPage(() => import("../pages/VersionsPage").then((module) => module.VersionsPage));
const TeamPage = lazyPage(() => import("../pages/TeamPage").then((module) => module.TeamPage));
const AccessPage = lazyPage(() => import("../pages/AccessPage").then((module) => module.AccessPage));
const ProjectSettingsPage = lazyPage(() => import("../pages/ProjectSettingsPage").then((module) => module.ProjectSettingsPage));
const RunPage = lazyPage(() => import("../pages/RunPage").then((module) => module.RunPage));
const AccountPage = lazyPage(() => import("../pages/AccountPage").then((module) => module.AccountPage));
const InboxPage = lazyPage(() => import("../pages/InboxPage").then((module) => module.InboxPage));
const NewProjectPage = lazyPage(() => import("../pages/NewProjectPage").then((module) => module.NewProjectPage));
const NewOrganisationPage = lazyPage(() => import("../pages/NewOrganisationPage").then((module) => module.NewOrganisationPage));
const AdminPage = lazyPage(() => import("../pages/AdminPage").then((module) => module.AdminPage));

type ProjectView = "files" | "history" | "reviews" | "versions" | "team" | "access" | "settings";

const projectPages: { view: ProjectView; label: string; icon: ReactNode }[] = [
  { view: "files", label: "Fichiers", icon: <FileText aria-hidden size={20} /> },
  { view: "history", label: "Historique", icon: <History aria-hidden size={20} /> },
  { view: "reviews", label: "Revues", icon: <MessageSquare aria-hidden size={20} /> },
  { view: "versions", label: "Versions", icon: <Tag aria-hidden size={20} /> },
  { view: "team", label: "Équipe et accès", icon: <Users aria-hidden size={20} /> },
  { view: "access", label: "Accès aux fichiers", icon: <FileLock aria-hidden size={20} /> },
  { view: "settings", label: "Réglages", icon: <Settings2 aria-hidden size={20} /> },
];

export function WebApp() {
  return (
    <ToastProvider>
      <SessionProvider>
        <Gate />
      </SessionProvider>
    </ToastProvider>
  );
}

function Gate() {
  const { principal, generation } = useSession();
  // Signing out or switching account purges everything learned in the session.
  useEffect(() => {
    if (!principal) forgetKnownProjects();
  }, [principal]);
  if (!principal) return <LoginPage />;
  return <ProjectContextsProvider key={generation}><Routes /></ProjectContextsProvider>;
}

function Routes() {
  const { path, query } = useLocation();
  const { selected } = useProjectContexts();

  // Once signed in: the sign-in page opens none of them.
  useEffect(preloadPages, []);
  useEffect(() => {
    if (path === "/") navigate("/projects", { replace: true });
  }, [path]);

  if (path === "/projects/new") {
    return <Frame crumbs={[{ label: "Projets", to: "/projects" }, { label: "Nouveau projet" }]}><NewProjectPage /></Frame>;
  }

  if (path === "/organisations/new") {
    return <Frame crumbs={[{ label: "Projets", to: "/projects" }, { label: "Nouvelle organisation" }]}><NewOrganisationPage /></Frame>;
  }

  const project = matchRoute("/projects/:project/*", path);
  if (project) {
    const [view = "files", ...detail] = project["*"].split("/").map((part) => {
      try {
        return decodeURIComponent(part);
      } catch {
        return "";
      }
    });
    const known = projectPages.some((page) => page.view === view) ? (view as ProjectView) : "files";
    return (
      <ProjectProvider key={project.project} spaceId={project.project}>
        <ProjectFrame view={known} detail={detail.filter(Boolean)} layer={query.get("layer") ?? undefined} />
      </ProjectProvider>
    );
  }
  let page: ReactNode;
  let title = "";
  if (matchRoute("/settings/appearance", path)) {
    page = <AppearanceSettings surface="web" />;
    title = "Apparence";
  } else if (matchRoute("/settings/account", path)) {
    page = <AccountPage />;
    title = "Compte";
  } else if (matchRoute("/admin", path) || matchRoute("/admin/:section", path)) {
    page = <AdminPage section={matchRoute("/admin/:section", path)?.section} />;
    title = "Administration";
  } else if (matchRoute("/inbox", path) || matchRoute("/inbox/:section", path)) {
    page = <InboxPage section={matchRoute("/inbox/:section", path)?.section} />;
    title = "Boîte de réception";
  } else page = <ProjectsPage key={selected?.id} />;
  return (
    <Frame crumbs={[{ label: "Projets", to: "/projects" }, ...(title ? [{ label: title }] : [])]}>
      {page}
    </Frame>
  );
}

function Frame({ children, crumbs, projectNav, commands = [] }: { children: ReactNode; crumbs: Crumb[]; projectNav?: ReactNode; commands?: Command[] }) {
  const { principal, signOut } = useSession();
  const { data, selected, select, openAllProjects } = useProjectContexts();
  const [paletteOpen, setPaletteOpen] = useState(false);
  const openPalette = useCallback(() => setPaletteOpen(true), []);
  useCommandPaletteShortcut(openPalette);
  const admin = principal?.instanceAdministrator === true;
  const projects = knownProjects(selected?.id);

  const allCommands = useMemo<Command[]>(
    () => [
      ...commands,
      ...projects.map((project) => ({
        id: `project:${project.spaceId}`,
        group: "Projets",
        label: project.name,
        icon: <FolderTree aria-hidden size={16} />,
        run: () => openProject(project.spaceId),
      })),
      { id: "projects", group: "Pages", label: "Tous les projets", icon: <FolderTree aria-hidden size={16} />, run: openAllProjects },
      { id: "account", group: "Pages", label: "Compte", icon: <User aria-hidden size={16} />, run: () => navigate("/settings/account") },
      { id: "appearance", group: "Pages", label: "Apparence", icon: <Palette aria-hidden size={16} />, run: () => navigate("/settings/appearance") },
      { id: "inbox", group: "Pages", label: "Boîte de réception", icon: <Inbox aria-hidden size={16} />, run: () => navigate("/inbox") },
      ...(admin ? [{ id: "admin", group: "Pages", label: "Administration de l’instance", icon: <Shield aria-hidden size={16} />, run: () => navigate("/admin") }] : []),
      { id: "theme-dark", group: "Actions", label: "Thème sombre", keywords: ["apparence"], run: () => setAppearance({ theme: "dark" }) },
      { id: "theme-light", group: "Actions", label: "Thème clair", keywords: ["apparence"], run: () => setAppearance({ theme: "light" }) },
      { id: "theme-system", group: "Actions", label: "Thème du système", keywords: ["apparence"], run: () => setAppearance({ theme: "system" }) },
      { id: "logout", group: "Actions", label: "Se déconnecter", icon: <LogOut aria-hidden size={16} />, run: () => void signOut() },
    ],
    [commands, projects.map((project) => project.spaceId).join("|"), admin, signOut, openAllProjects],
  );

  return (
    <>
      <AppShell
        sidebar={
          <>
            <ContextSelector />
            <NavSection title="Projets">
              <AllProjectsNav currentContextIsPersonal={selected?.kind === "personal"} onOpen={openAllProjects} />
              {projects.slice(0, 6).map((project) => (
                <NavItem key={project.spaceId} to={`/projects/${segment(project.spaceId)}`} label={project.name} dot="muted" />
              ))}
              <PersonalProjectsNav context={data?.personalProjectsEnabled ? data.contexts.find((item) => item.kind === "personal") : undefined} selected={selected?.kind === "personal"} onSelect={select} />
            </NavSection>
            {projectNav}
          </>
        }
        sidebarFooter={
          <>
            <ul className="layrs-nav">
              {admin && <NavItem to="/admin" label="Administration" icon={<Shield aria-hidden size={20} />} />}
              <NavItem to="/inbox" label="Boîte de réception" icon={<Inbox aria-hidden size={20} />} />
              <NavItem to="/settings/appearance" label="Paramètres" icon={<Settings aria-hidden size={20} />} />
            </ul>
            <ThemeSwitcher />
            <StatusDot tone="success">Connecté à {location.host}</StatusDot>
          </>
        }
        topbar={<Breadcrumbs items={crumbs} />}
        topbarActions={
          <>
            <SearchTrigger onOpen={openPalette} label="Rechercher…" />
            <Menu
              label={`Compte de ${principal?.displayName || "cet utilisateur"}`}
              trigger={<Avatar name={principal?.displayName || principal?.principalId || "?"} size={32} />}
              items={[
                { id: "account", label: "Compte et sécurité", icon: <User aria-hidden size={16} />, onSelect: () => navigate("/settings/account") },
                { id: "appearance", label: "Apparence", icon: <Palette aria-hidden size={16} />, onSelect: () => navigate("/settings/appearance") },
                { id: "logout", label: "Se déconnecter", icon: <LogOut aria-hidden size={16} />, danger: true, onSelect: () => void signOut() },
              ]}
            />
          </>
        }
      >
        {children}
      </AppShell>
      <CommandPalette
        open={paletteOpen}
        onClose={() => setPaletteOpen(false)}
        commands={allCommands}
        scopeNote="Projets ouverts pendant cette session, pages et actions disponibles."
      />
    </>
  );
}

/** `detail` is the sub-route: a capture, a review, a review's run, or a team/settings section. */
function ProjectFrame({ view, detail, layer }: { view: ProjectView; detail: string[]; layer?: string }) {
  const project = useProject();
  const key = segment(project.spaceId);
  const current = projectPages.find((page) => page.view === view);
  const subPage =
    view === "history" && detail[0]
      ? "Capture"
      : view === "reviews" && detail[0]
        ? detail[1] === "runs" && detail[2]
          ? "Validation"
          : "Revue"
        : null;

  const commands = useMemo<Command[]>(
    () =>
      projectPages.map((page) => ({
        id: `page:${page.view}`,
        group: `Dans ${project.name}`,
        label: page.label,
        icon: page.icon,
        run: () => navigate(`/projects/${key}/${page.view}`),
      })),
    [key, project.name],
  );

  let content: ReactNode;
  if (project.loading && !project.bootstrap)
    content = (
      <div className="layrs-page">
        <Loading label="Ouverture du projet…" />
      </div>
    );
  else if (project.error)
    content = (
      <div className="layrs-page">
        <EmptyState
          icon={<FolderTree size={22} />}
          title="Ce projet n’est pas accessible"
          actions={
            <>
              <Button onClick={() => navigate("/projects")}>Retour aux projets</Button>
              <Button variant="primary" onClick={() => void project.reload()}>
                Réessayer
              </Button>
            </>
          }
        >
          <Banner tone="danger">{project.error}</Banner>
        </EmptyState>
      </div>
    );
  else if (view === "team" && !project.contextKind)
    content = <div className="layrs-page"><Loading label="Vérification de l’espace du projet…" /></div>;
  else if (view === "team" && project.contextKind === "personal")
    content = <div className="layrs-page"><PageHeader title="Projet personnel" /><EmptyState icon={<User size={22} />} title="Accès réservé à votre compte">Ce projet personnel ne possède ni équipe ni invitations.</EmptyState></div>;
  else
    content = {
      files: <FilesPage />,
      history: <HistoryPage key={detail[0] ?? ""} capture={detail[0]} />,
      reviews: !detail[0] ? (
        <ReviewsPage />
      ) : detail[1] === "runs" && detail[2] ? (
        <RunPage reviewId={detail[0]} runId={detail[2]} />
      ) : (
        <ReviewDetailPage reviewId={detail[0]} />
      ),
      versions: <VersionsPage />,
      team: <TeamPage section={detail[0]} />,
      access: <AccessPage />,
      settings: <ProjectSettingsPage section={detail[0]} layer={layer} />,
    }[view];

  return (
    <Frame
      crumbs={[
        { label: project.name, to: `/projects/${key}/files` },
        { label: current?.label ?? "Fichiers", to: subPage ? `/projects/${key}/${view}` : undefined },
        ...(subPage ? [{ label: subPage }] : []),
      ]}
      projectNav={
        <NavSection title={project.name}>
          {projectPages.map((page) => (
            <NavItem key={page.view} to={`/projects/${key}/${page.view}`} label={page.label} icon={page.icon} />
          ))}
        </NavSection>
      }
      commands={commands}
    >
      {content}
    </Frame>
  );
}
