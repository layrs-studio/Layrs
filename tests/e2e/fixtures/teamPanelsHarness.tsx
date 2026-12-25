import { Fragment, createElement } from "react";
import { createRoot } from "react-dom/client";
import {
  AccessPanel,
  AccountsPanel,
  AutomationsPanel,
  InvitationInbox,
  InvitationsPanel,
  MembersPanel,
  ProjectActivity,
  ProtectionsPanel,
  ReviewDetail,
  ServiceAccountsPanel,
  TeamsPanel,
  ToastProvider,
  TokensPanel,
  WebhooksPanel,
  type LayerRef,
  type TeamTransport,
} from "../../../packages/ui/src";
import type { CollabTransport } from "../../../packages/ui/src/collab/types";
import type { Directory } from "../../../packages/ui/src/team/useDirectory";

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

/** Every panel that reads the server, while each read fails. Returns the reads asked so far. */
export function mountFailingPanels(host: HTMLElement) {
  const reads: string[] = [];
  const refuse = async (read: string) => { reads.push(read); throw new Error("backend_error"); };
  const administration: TeamTransport = (command: { action: string }) => refuse(command.action);
  const props = { ...shared, directory: { ...directory, reload: () => refuse("directory").catch(() => {}) }, administration };
  createRoot(host).render(createElement(ToastProvider, null, createElement(Fragment, null,
    createElement(TokensPanel, { ...props, onCurrentRevoked: () => {} }),
    createElement(InvitationInbox, { ...props, projectName: () => undefined, onOpenProject: () => {} }),
    createElement(InvitationsPanel, { ...props, self: null }),
    createElement(ProjectActivity, { ...props, onOpenReview: () => {} }),
    createElement(WebhooksPanel, { ...props, canManage: true }),
    createElement(AccountsPanel, { ...props, selfId: "principal:alice" }),
    createElement(ServiceAccountsPanel, props),
    createElement(AutomationsPanel, { ...props, onEdit: () => {} }),
    createElement(ProtectionsPanel, { ...props, canConfigure: true }),
    createElement(TeamsPanel, props),
    createElement(AccessPanel, { ...props, self: null, canChange: true, loadContext: () => refuse("files"), loadPage: () => refuse("files") }),
  )));
  return reads;
}

/** Protections and file access, whose reads of a Layer are answered on demand. */
export function mountLayerPanels(host: HTMLElement) {
  const answers = new Map<string, () => void>();
  const administration: TeamTransport = <T,>(command: { action: string; layer?: string }) => new Promise<T>((resolve) => {
    const protection = { minimumApprovals: command.layer === "layer:main" ? 2 : 1, trustedRunnerPrincipalIds: [], maximumProofAgeSeconds: 3600 };
    answers.set(`protection ${command.layer}`, () => resolve(protection as T));
  });
  const loadContext = async () => ({
    principalId: "principal:alice", spaceId: "space:demo", currentPolicySetId: id("a"), authorizationEpoch: 1,
    layers: layers.map(({ layerId, name, headStepIds }) => ({ record: { layerId, name }, headStepIds })),
  });
  const loadPage = (request: { stepId: string }) => new Promise((resolve) => {
    const layer = layers.find((item) => item.headStepIds.includes(request.stepId))!;
    answers.set(`access ${layer.layerId}`, () => resolve({
      schemaVersion: "layrs.projection-page.v1", principalId: "principal:alice", spaceId: "space:demo", stepId: request.stepId, rootTreeId: id("f"),
      policySetId: id("a"), authorizationEpoch: 1, offset: 0, nextCursor: null,
      entries: [{ path: `${layer.name}.txt`, target: { kind: "file", fileId: id("1") }, executable: false, contentReadable: true, writable: true }],
    }));
  });
  createRoot(host).render(createElement(ToastProvider, null,
    createElement(ProtectionsPanel, { ...shared, administration, canConfigure: true }),
    createElement(AccessPanel, { ...shared, self: { principalId: "principal:alice", displayName: "Alice" }, canChange: true, loadContext, loadPage }),
  ));
  return { answer: (layer: string) => ["protection", "access"].forEach((panel) => answers.get(`${panel} ${layer}`)?.()) };
}

/** The members of a project whose only administrator cannot change their own role. */
export function mountOwnMembership(host: HTMLElement) {
  const self = { principalId: "principal:alice", displayName: "Alice", kind: "account" };
  createRoot(host).render(createElement(ToastProvider, null, createElement(MembersPanel, {
    directory: { ...directory, members: [self], error: "" }, administration: async () => { throw new Error("unexpected"); }, projectName: "Démo", self,
  })));
}

/** A review whose first read fails. */
export function mountReview(host: HTMLElement) {
  let reads = 0;
  const transport = (async (command: { action: string }) => {
    if (command.action !== "review" || reads++ === 0) throw new Error("backend_error");
    return {
      lifecycle: "open", decisionState: { state: "pending", approvals: 0, requiredApprovals: 1, blockingDecisions: 0, stale: false }, integration: null,
      versions: [{ spaceId: "space:demo", reviewId: "review:1", version: 1, title: "Revue relue", proposedStepId: id("c"), layerId: "layer:main", authorPrincipalId: "principal:bob", participants: [] }],
      actions: [], commentCorrections: [],
    };
  }) as CollabTransport;
  createRoot(host).render(createElement(ToastProvider, null, createElement(ReviewDetail, {
    scope: "team-panels", transport, spaceId: "space:demo", reviewId: "review:1", version: null, references: { layers: [], markers: [], releases: [], restricted: false },
    tab: "discussion", onTabChange: () => {}, onOpenVersion: () => {}, onOpenRun: () => {},
  })));
}
