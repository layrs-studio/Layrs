import { Fragment, createElement } from "react";
import { createRoot } from "react-dom/client";
import {
  AccessPanel,
  AccountsPanel,
  AutomationsPanel,
  InvitationInbox,
  ProjectActivity,
  ProtectionsPanel,
  ServiceAccountsPanel,
  TeamsPanel,
  ToastProvider,
  TokensPanel,
  WebhooksPanel,
  type Directory,
  type LayerRef,
  type TeamTransport,
} from "../../../packages/ui/src";

const id = (letter: string) => `blake3:${letter.repeat(64)}`;
const layers: LayerRef[] = [
  { layerId: "layer:main", name: "main", headStepIds: [id("c")] },
  { layerId: "layer:draft", name: "draft", headStepIds: [id("d")] },
];
const directory: Directory = {
  members: [], accounts: [], teams: [], management: null, rules: null, policies: null, canAdminister: true, canManage: true,
  loading: false, error: "Les informations de l’équipe n’ont pas pu être lues.", rulesError: "", people: new Map(), reload: async () => {},
};
const shared = { scope: "team-panels", directory, layers, projectName: "Démo" };

/** Every panel that reads the server by itself, while each read fails. */
export function mountFailingPanels(host: HTMLElement) {
  const refuse = async () => { throw new Error("backend_error"); };
  const administration: TeamTransport = refuse;
  const props = { ...shared, administration };
  createRoot(host).render(createElement(ToastProvider, null, createElement(Fragment, null,
    createElement(TokensPanel, { ...props, onCurrentRevoked: () => {} }),
    createElement(InvitationInbox, { ...props, projectName: () => undefined, onOpenProject: () => {} }),
    createElement(ProjectActivity, { ...props, onOpenReview: () => {} }),
    createElement(WebhooksPanel, { ...props, canManage: true }),
    createElement(AccountsPanel, { ...props, selfId: "principal:alice" }),
    createElement(ServiceAccountsPanel, props),
    createElement(AutomationsPanel, { ...props, onEdit: () => {} }),
    createElement(ProtectionsPanel, { ...props, canConfigure: true }),
    createElement(TeamsPanel, props),
    createElement(AccessPanel, { ...props, self: null, canChange: true, loadContext: refuse, loadPage: refuse }),
  )));
}
